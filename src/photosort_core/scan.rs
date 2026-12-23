use crate::photosort_core::database::Database;
use crate::photosort_core::error::Result;
use crate::photosort_core::exif::require_exiftool;
use crate::photosort_core::import::{
    hash_file, hash_matches, is_partial, register_inplace_file, register_sidecar, ExiftoolGuard,
    Library, DB_DATE_FORMAT,
};
use crate::photosort_core::media::detect_media_type;
use crate::photosort_core::prompt::{ask, confirm};
use crate::photosort_core::sidecar::find_sidecars;
use rusqlite::params;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use walkdir::WalkDir;

/// Result of scanning a library for changes.
#[derive(Debug, Default)]
pub struct ScanResult {
    pub missing_files: Vec<MissingFile>,
    pub new_files: Vec<PathBuf>,
    pub modified_sidecars: Vec<ModifiedSidecar>,
    pub orphaned_sidecars: Vec<OrphanedSidecar>,
    pub modified_media: Vec<ModifiedMedia>,
    pub new_sidecars: Vec<NewSidecar>,
    /// Files and directories that could not be checked.
    pub unreadable: Vec<UnreadableFile>,
}

/// A sidecar on disk next to a recorded media that has no row for it.
#[derive(Debug)]
pub struct NewSidecar {
    pub media_id: i64,
    pub path: PathBuf,
}

#[derive(Debug)]
pub struct UnreadableFile {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug)]
pub struct ModifiedMedia {
    pub id: i64,
    pub filename: String,
    pub relpath: String,
    pub old_hash: String,
    pub new_hash: String,
    pub file_size: i64,
    pub path: PathBuf,
}

#[derive(Debug)]
pub struct MissingFile {
    pub id: i64,
    pub filename: String,
    pub relpath: String,
    pub media_type: String,
    pub expected_path: PathBuf,
}

#[derive(Debug)]
pub struct ModifiedSidecar {
    pub id: i64,
    pub media_id: i64,
    pub filename: String,
    pub old_hash: String,
    pub new_hash: String,
    pub path: PathBuf,
}

#[derive(Debug)]
pub struct OrphanedSidecar {
    pub id: i64,
    pub filename: String,
    pub relpath: String,
    pub expected_path: PathBuf,
}

impl ScanResult {
    pub fn is_clean(&self) -> bool {
        self.missing_files.is_empty()
            && self.new_files.is_empty()
            && self.modified_sidecars.is_empty()
            && self.orphaned_sidecars.is_empty()
            && self.modified_media.is_empty()
            && self.new_sidecars.is_empty()
            && self.unreadable.is_empty()
    }
}

/// Check whether `path` is a regular file. Fail if that cannot be determined, for example
/// because of missing permissions, so that such a file is not reported as missing.
fn is_present(path: &Path) -> io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.is_file()),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

fn unreadable(path: &Path, reason: impl ToString) -> UnreadableFile {
    UnreadableFile {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    }
}

/// Scan a library for filesystem changes. When `verify_media` is set, every media file is
/// re-hashed to detect content drift (expensive: reads the whole library).
///
/// Removes unfinished copies left by interrupted runs, so hold `lock_library` during the call.
pub fn scan_library(lib: &Library, verify_media: bool) -> Result<ScanResult> {
    let root = lib.root();
    let db = lib.database();

    let mut result = ScanResult::default();

    println!("Scanning library for changes...");

    // Phase 1: Check for missing files (in DB but not on disk)
    println!("\nChecking for missing files...");
    result.missing_files = find_missing_files(db, root, &mut result.unreadable)?;

    // Phase 2: Check for orphaned sidecars
    println!("Checking for orphaned sidecars...");
    result.orphaned_sidecars = find_orphaned_sidecars(db, root, &mut result.unreadable)?;

    // Phase 3: Check for modified sidecars
    println!("Checking for modified sidecars...");
    result.modified_sidecars = find_modified_sidecars(db, root, &mut result.unreadable)?;

    // Phase 4: Check for new files (on disk but not in DB)
    println!("Checking for new files...");
    result.new_files = find_new_files(db, root, &mut result.unreadable)?;

    result.new_sidecars = find_new_sidecars(db, root)?;

    // Phase 5 (opt-in): re-hash media to detect content drift
    if verify_media {
        println!("Verifying media hashes (this reads every file)...");
        result.modified_media = find_modified_media(db, root, &mut result.unreadable)?;
    }

    Ok(result)
}

/// Find media whose on-disk content no longer matches the hash stored in the database.
/// Re-hashes every media file, so this is only run when explicitly requested.
fn find_modified_media(
    db: &Database,
    root: &Path,
    problems: &mut Vec<UnreadableFile>,
) -> Result<Vec<ModifiedMedia>> {
    let mut modified = Vec::new();

    let mut stmt = db
        .connection_ref()
        .prepare("SELECT id, filename, relpath, hash FROM media")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;

    let mut total = 0usize;
    for row in rows {
        let (id, filename, relpath, old_hash) = row?;
        let path = root.join(&relpath).join(&filename);
        if !path.is_file() {
            continue; // missing files handled separately
        }
        total += 1;
        if total % 100 == 0 {
            println!("  verified {}", total);
        }
        match hash_file(&path) {
            Ok(new_hash) if !hash_matches(&old_hash, &new_hash) => {
                let file_size = std::fs::metadata(&path).map(|m| m.len() as i64).unwrap_or(0);
                modified.push(ModifiedMedia {
                    id,
                    filename,
                    relpath,
                    old_hash,
                    new_hash,
                    file_size,
                    path,
                });
            }
            Ok(_) => {}
            Err(e) => problems.push(unreadable(&path, e)),
        }
    }

    Ok(modified)
}

/// Find files that are in the database but missing from disk.
fn find_missing_files(
    db: &Database,
    root: &Path,
    problems: &mut Vec<UnreadableFile>,
) -> Result<Vec<MissingFile>> {
    let mut missing = Vec::new();

    let mut stmt = db.connection_ref().prepare(
        "SELECT id, filename, relpath, media_type FROM media"
    )?;

    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;

    for row in rows {
        let (id, filename, relpath, media_type) = row?;
        let expected_path = root.join(&relpath).join(&filename);

        match is_present(&expected_path) {
            Ok(true) => {}
            Ok(false) => missing.push(MissingFile {
                id,
                filename,
                relpath,
                media_type,
                expected_path,
            }),
            Err(e) => problems.push(unreadable(&expected_path, e)),
        }
    }

    Ok(missing)
}

/// Find sidecars that are in the database but missing from disk.
fn find_orphaned_sidecars(
    db: &Database,
    root: &Path,
    problems: &mut Vec<UnreadableFile>,
) -> Result<Vec<OrphanedSidecar>> {
    let mut orphaned = Vec::new();

    let mut stmt = db.connection_ref().prepare(
        "SELECT s.id, s.filename, m.relpath
         FROM sidecars s
         JOIN media m ON s.media_id = m.id"
    )?;

    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    for row in rows {
        let (id, filename, relpath) = row?;
        let expected_path = root.join(&relpath).join(&filename);

        match is_present(&expected_path) {
            Ok(true) => {}
            Ok(false) => orphaned.push(OrphanedSidecar {
                id,
                filename,
                relpath,
                expected_path,
            }),
            Err(e) => problems.push(unreadable(&expected_path, e)),
        }
    }

    Ok(orphaned)
}

/// Find sidecars that have been modified since import.
fn find_modified_sidecars(
    db: &Database,
    root: &Path,
    problems: &mut Vec<UnreadableFile>,
) -> Result<Vec<ModifiedSidecar>> {
    let mut modified = Vec::new();

    let mut stmt = db.connection_ref().prepare(
        "SELECT s.id, s.media_id, s.filename, s.hash, m.relpath
         FROM sidecars s
         JOIN media m ON s.media_id = m.id"
    )?;

    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;

    for row in rows {
        let (id, media_id, filename, old_hash, relpath) = row?;
        let path = root.join(&relpath).join(&filename);

        if path.is_file() {
            match hash_file(&path) {
                Ok(new_hash) if new_hash != old_hash => modified.push(ModifiedSidecar {
                    id,
                    media_id,
                    filename,
                    old_hash,
                    new_hash,
                    path,
                }),
                Ok(_) => {}
                Err(e) => problems.push(unreadable(&path, e)),
            }
        }
    }

    Ok(modified)
}

/// Find files on disk that are not in the database.
fn find_new_files(
    db: &Database,
    root: &Path,
    problems: &mut Vec<UnreadableFile>,
) -> Result<Vec<PathBuf>> {
    // Get all known file paths from DB
    let mut known_paths: HashSet<PathBuf> = HashSet::new();

    // Add media files
    let mut stmt = db.connection_ref().prepare(
        "SELECT relpath, filename FROM media"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (relpath, filename) = row?;
        known_paths.insert(root.join(&relpath).join(&filename));
    }

    // Add sidecar files
    let mut stmt = db.connection_ref().prepare(
        "SELECT m.relpath, s.filename FROM sidecars s JOIN media m ON s.media_id = m.id"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (relpath, filename) = row?;
        known_paths.insert(root.join(&relpath).join(&filename));
    }

    // Scan filesystem
    let mut new_files = Vec::new();
    let images_dir = root.join("images");
    let videos_dir = root.join("videos");

    for dir in [&images_dir, &videos_dir] {
        if !dir.exists() {
            continue;
        }

        for entry in WalkDir::new(dir) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    problems.push(unreadable(e.path().unwrap_or(dir), &e));
                    continue;
                }
            };
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            // Skip database file
            if path.file_name().map(|f| f == "library.db").unwrap_or(false) {
                continue;
            }

            // the library lock is held, so no running photosort is still writing this
            if is_partial(path) {
                match std::fs::remove_file(path) {
                    Ok(()) => println!("  removed unfinished copy {}", path.display()),
                    Err(e) => problems.push(unreadable(path, e)),
                }
                continue;
            }

            if known_paths.contains(path) {
                continue;
            }

            // Check if it's a media file
            if detect_media_type(path).is_some() {
                new_files.push(path.to_path_buf());
            }
        }
    }

    Ok(new_files)
}

/// Find sidecars on disk whose media is recorded without them.
fn find_new_sidecars(db: &Database, root: &Path) -> Result<Vec<NewSidecar>> {
    let conn = db.connection_ref();
    let mut stmt = conn.prepare("SELECT media_id, filename FROM sidecars")?;
    // lowercased because a case-insensitive file system reports either case
    let known = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?.to_lowercase())))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;

    let mut stmt = conn.prepare("SELECT id, relpath, filename FROM media")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (media_id, relpath, filename) = row?;
        let media_path = root.join(&relpath).join(&filename);
        if !media_path.is_file() {
            continue;
        }
        for path in find_sidecars(&media_path) {
            let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            if !known.contains(&(media_id, name)) {
                found.push(NewSidecar { media_id, path });
            }
        }
    }
    Ok(found)
}

/// Interactive handler for scan results.
pub fn handle_scan_results(lib: &mut Library, result: &ScanResult) -> Result<()> {
    if result.is_clean() {
        println!("\nLibrary is clean. No changes detected.");
        return Ok(());
    }

    println!("\n─────────────────────────────────");
    println!("Scan Summary:");
    println!("  Missing files:      {}", result.missing_files.len());
    println!("  Orphaned sidecars:  {}", result.orphaned_sidecars.len());
    println!("  Modified sidecars:  {}", result.modified_sidecars.len());
    println!("  Modified media:     {}", result.modified_media.len());
    println!("  New files:          {}", result.new_files.len());
    println!("  New sidecars:       {}", result.new_sidecars.len());
    println!("  Unreadable:         {}", result.unreadable.len());
    println!("─────────────────────────────────\n");

    if !result.unreadable.is_empty() {
        println!("Could not check {} path(s), their records are unchanged:", result.unreadable.len());
        for f in &result.unreadable {
            println!("  - {}: {}", f.path.display(), f.reason);
        }
        println!();
    }

    // new files come first because a renamed file is also reported as missing until its
    // record has moved, and removing that record would lose its metadata
    if !result.new_files.is_empty() {
        require_exiftool()?;
        handle_new_files(lib, &result.new_files)?;
    }
    if !result.new_sidecars.is_empty() {
        handle_new_sidecars(lib, &result.new_sidecars)?;
    }

    let root = lib.root().to_path_buf();
    let missing_files = find_missing_files(lib.database(), &root, &mut Vec::new())?;
    if !missing_files.is_empty() {
        handle_missing_files(lib, &missing_files)?;
    }

    let orphaned_sidecars = find_orphaned_sidecars(lib.database(), &root, &mut Vec::new())?;
    if !orphaned_sidecars.is_empty() {
        handle_orphaned_sidecars(lib, &orphaned_sidecars)?;
    }

    // Handle modified sidecars
    if !result.modified_sidecars.is_empty() {
        handle_modified_sidecars(lib, &result.modified_sidecars)?;
    }

    // Handle modified media (content drift at a known path)
    if !result.modified_media.is_empty() {
        handle_modified_media(lib, &result.modified_media)?;
    }

    Ok(())
}

fn handle_modified_media(lib: &mut Library, modified: &[ModifiedMedia]) -> Result<()> {
    println!("Modified media ({}):", modified.len());
    for m in modified.iter().take(10) {
        println!("  - {}/{} (content changed on disk)", m.relpath, m.filename);
    }
    if modified.len() > 10 {
        println!("  ... and {} more", modified.len() - 10);
    }

    println!("\nIf you did not edit these files, they are damaged. Answer no and restore them from a backup.");
    if !confirm("Update database with new media hashes?", false)? {
        println!("Skipped.");
        return Ok(());
    }

    let conn = lib.database_mut().connection();
    let mut tx = conn.transaction()?;
    let mut updated = 0usize;
    for m in modified {
        // a savepoint per row so a hash already owned by another record only skips this one
        let sp = tx.savepoint()?;
        match sp.execute(
            "UPDATE media SET hash = ?1, file_size = ?2 WHERE id = ?3",
            params![m.new_hash, m.file_size, m.id],
        ) {
            Ok(_) => {
                sp.commit()?;
                updated += 1;
            }
            Err(e) => {
                log::warn!("Failed to update {}/{}: {}", m.relpath, m.filename, e);
                println!(
                    "  [!] skipped {}/{}: its new content matches another library record",
                    m.relpath, m.filename
                );
            }
        }
    }
    tx.commit()?;
    println!("Updated {} media records.", updated);
    Ok(())
}

fn handle_missing_files(lib: &mut Library, missing: &[MissingFile]) -> Result<()> {
    println!("Missing files ({}):", missing.len());
    for (i, f) in missing.iter().enumerate() {
        println!("  {}. {} ({})", i + 1, f.filename, f.media_type);
        println!("     Expected: {}", f.expected_path.display());
    }

    println!("\nThese files are in the database but not on disk.");
    println!("Options:");
    println!("  [R] Remove all from database (they were intentionally deleted)");
    println!("  [S] Select individually which to remove");
    println!("  [I] Ignore (keep database records, maybe you'll restore from backup)");
    let choice = ask("\nChoice [R/S/I]: ")?.unwrap_or_default();

    match choice.to_uppercase().as_str() {
        "R" => {
            let conn = lib.database_mut().connection();
            let tx = conn.transaction()?;
            for f in missing {
                tx.execute("DELETE FROM media WHERE id = ?1", params![f.id])?;
            }
            tx.commit()?;
            println!("Removed {} records from database.", missing.len());
        }
        "S" => {
            let conn = lib.database_mut().connection();
            let tx = conn.transaction()?;
            let mut removed = 0;
            for f in missing {
                if confirm(&format!("Remove '{}' from database?", f.filename), false)? {
                    tx.execute("DELETE FROM media WHERE id = ?1", params![f.id])?;
                    removed += 1;
                }
            }
            tx.commit()?;
            println!("Removed {} records from database.", removed);
        }
        _ => {
            println!("Keeping database records unchanged.");
        }
    }

    Ok(())
}

fn handle_orphaned_sidecars(lib: &mut Library, orphaned: &[OrphanedSidecar]) -> Result<()> {
    println!("\nOrphaned sidecars ({}):", orphaned.len());
    for f in orphaned.iter().take(10) {
        println!("  - {}", f.filename);
    }
    if orphaned.len() > 10 {
        println!("  ... and {} more", orphaned.len() - 10);
    }

    if confirm("\nRemove orphaned sidecar records from database?", true)? {
        let conn = lib.database_mut().connection();
        let tx = conn.transaction()?;
        for f in orphaned {
            tx.execute("DELETE FROM sidecars WHERE id = ?1", params![f.id])?;
        }
        tx.commit()?;
        println!("Removed {} orphaned sidecar records.", orphaned.len());
    }

    Ok(())
}

fn handle_modified_sidecars(lib: &mut Library, modified: &[ModifiedSidecar]) -> Result<()> {
    println!("\nModified sidecars ({}):", modified.len());
    for f in modified.iter().take(10) {
        println!("  - {} (hash changed)", f.filename);
    }
    if modified.len() > 10 {
        println!("  ... and {} more", modified.len() - 10);
    }

    if confirm("\nUpdate database with new hashes?", true)? {
        let conn = lib.database_mut().connection();
        let tx = conn.transaction()?;
        let mut updated = 0;
        for f in modified {
            // file mtime in UTC, the same source and offset import uses
            // the file may have followed a renamed media since it was checked
            let Ok(metadata) = std::fs::metadata(&f.path) else {
                continue;
            };
            let modified_at = metadata
                .modified()
                .map(OffsetDateTime::from)
                .unwrap_or_else(|_| OffsetDateTime::now_utc());
            updated += tx.execute(
                "UPDATE sidecars SET hash = ?1, modified_at = ?2, file_size = ?3 WHERE id = ?4",
                params![
                    f.new_hash,
                    modified_at.format(DB_DATE_FORMAT).unwrap(),
                    metadata.len() as i64,
                    f.id
                ],
            )?;
        }
        tx.commit()?;
        println!("Updated {} sidecar records.", updated);
    }

    Ok(())
}

fn handle_new_files(lib: &mut Library, new_files: &[PathBuf]) -> Result<()> {
    println!(
        "\nRegistering {} untracked file(s) into the database...",
        new_files.len()
    );

    let root = lib.root().to_path_buf();
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let imported_at_str = now.format(DB_DATE_FORMAT).unwrap();

    let conn = lib.database_mut().connection();
    let mut tx = conn.transaction()?;
    let exiftools = ExiftoolGuard;

    let mut media_added = 0u64;
    let mut sidecars_added = 0u64;
    let mut failed = 0usize;
    for (i, path) in new_files.iter().enumerate() {
        // one savepoint per file so an unreadable file only rolls back itself
        let sp = tx.savepoint()?;
        match register_inplace_file(&sp, &root, path, &imported_at_str) {
            Ok((m, s)) => {
                sp.commit()?;
                media_added += m;
                sidecars_added += s;
            }
            Err(e) => {
                failed += 1;
                log::warn!("Failed to register {}: {}", path.display(), e);
                println!("  [!] skipped {}: {}", path.display(), e);
            }
        }
        if (i + 1) % 100 == 0 || i + 1 == new_files.len() {
            println!("  hashed {}/{}", i + 1, new_files.len());
        }
    }
    drop(exiftools);

    tx.commit()?;
    println!(
        "Self-heal complete: registered {} media and {} sidecars into the database.",
        media_added, sidecars_added
    );
    if failed > 0 {
        println!("{} file(s) could not be registered (see warnings above).", failed);
    }
    Ok(())
}

fn handle_new_sidecars(lib: &mut Library, new_sidecars: &[NewSidecar]) -> Result<()> {
    let tx = lib.database_mut().connection().transaction()?;
    let mut added = 0usize;
    for sidecar in new_sidecars {
        match register_sidecar(&tx, sidecar.media_id, &sidecar.path) {
            Ok(n) => added += n,
            Err(e) => println!("  [!] skipped {}: {}", sidecar.path.display(), e),
        }
    }
    tx.commit()?;
    println!("Registered {} new sidecar(s) for media already in the database.", added);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scan_result_is_clean() {
        let result = ScanResult::default();
        assert!(result.is_clean());

        let result_with_missing = ScanResult {
            missing_files: vec![MissingFile {
                id: 1,
                filename: "test.jpg".to_string(),
                relpath: "images/2024/01-01".to_string(),
                media_type: "image".to_string(),
                expected_path: PathBuf::from("/test/images/2024/01-01/test.jpg"),
            }],
            ..Default::default()
        };
        assert!(!result_with_missing.is_clean());
    }
}
