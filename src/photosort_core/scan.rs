use crate::photosort_core::database::Database;
use crate::photosort_core::error::Result;
use crate::photosort_core::import::{
    hash_file, hash_matches, is_partial, register_inplace_file, ExiftoolGuard, Library,
    DB_DATE_FORMAT,
};
use crate::photosort_core::media::detect_media_type;
use rusqlite::params;
use std::collections::HashSet;
use std::io::{self, Write};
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
    }
}

/// Scan a library for filesystem changes. When `verify_media` is set, every media file is
/// re-hashed to detect content drift (expensive: reads the whole library).
pub fn scan_library(lib: &Library, verify_media: bool) -> Result<ScanResult> {
    let root = lib.root();
    let db = lib.database();

    let mut result = ScanResult::default();

    println!("Scanning library for changes...");

    // Phase 1: Check for missing files (in DB but not on disk)
    println!("\nChecking for missing files...");
    result.missing_files = find_missing_files(db, root)?;

    // Phase 2: Check for orphaned sidecars
    println!("Checking for orphaned sidecars...");
    result.orphaned_sidecars = find_orphaned_sidecars(db, root)?;

    // Phase 3: Check for modified sidecars
    println!("Checking for modified sidecars...");
    result.modified_sidecars = find_modified_sidecars(db, root)?;

    // Phase 4: Check for new files (on disk but not in DB)
    println!("Checking for new files...");
    result.new_files = find_new_files(db, root)?;

    // Phase 5 (opt-in): re-hash media to detect content drift
    if verify_media {
        println!("Verifying media hashes (this reads every file)...");
        result.modified_media = find_modified_media(db, root)?;
    }

    Ok(result)
}

/// Find media whose on-disk content no longer matches the hash stored in the database.
/// Re-hashes every media file, so this is only run when explicitly requested.
fn find_modified_media(db: &Database, root: &Path) -> Result<Vec<ModifiedMedia>> {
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
        if !path.exists() {
            continue; // missing files handled separately
        }
        total += 1;
        if total % 100 == 0 {
            println!("  verified {}", total);
        }
        if let Ok(new_hash) = hash_file(&path) {
            if !hash_matches(&old_hash, &new_hash) {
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
        }
    }

    Ok(modified)
}

/// Find files that are in the database but missing from disk.
fn find_missing_files(db: &Database, root: &Path) -> Result<Vec<MissingFile>> {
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

        if !expected_path.exists() {
            missing.push(MissingFile {
                id,
                filename,
                relpath,
                media_type,
                expected_path,
            });
        }
    }

    Ok(missing)
}

/// Find sidecars that are in the database but missing from disk.
fn find_orphaned_sidecars(db: &Database, root: &Path) -> Result<Vec<OrphanedSidecar>> {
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

        if !expected_path.exists() {
            orphaned.push(OrphanedSidecar {
                id,
                filename,
                relpath,
                expected_path,
            });
        }
    }

    Ok(orphaned)
}

/// Find sidecars that have been modified since import.
fn find_modified_sidecars(db: &Database, root: &Path) -> Result<Vec<ModifiedSidecar>> {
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

        if path.exists() {
            if let Ok(new_hash) = hash_file(&path) {
                if new_hash != old_hash {
                    modified.push(ModifiedSidecar {
                        id,
                        media_id,
                        filename,
                        old_hash,
                        new_hash,
                        path,
                    });
                }
            }
        }
    }

    Ok(modified)
}

/// Find files on disk that are not in the database.
fn find_new_files(db: &Database, root: &Path) -> Result<Vec<PathBuf>> {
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

        for entry in WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            // Skip database file
            if path.file_name().map(|f| f == "library.db").unwrap_or(false) {
                continue;
            }

            // Skip if already known or an unfinished copy
            if known_paths.contains(path) || is_partial(path) {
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
    println!("─────────────────────────────────\n");

    // Handle missing files
    if !result.missing_files.is_empty() {
        handle_missing_files(lib, &result.missing_files)?;
    }

    // Handle orphaned sidecars
    if !result.orphaned_sidecars.is_empty() {
        handle_orphaned_sidecars(lib, &result.orphaned_sidecars)?;
    }

    // Handle modified sidecars
    if !result.modified_sidecars.is_empty() {
        handle_modified_sidecars(lib, &result.modified_sidecars)?;
    }

    // Handle modified media (content drift at a known path)
    if !result.modified_media.is_empty() {
        handle_modified_media(lib, &result.modified_media)?;
    }

    // Handle new files
    if !result.new_files.is_empty() {
        handle_new_files(lib, &result.new_files)?;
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

    print!("\nUpdate database with new media hashes? [Y/n]: ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    if input.trim().eq_ignore_ascii_case("n") {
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
    print!("\nChoice [R/S/I]: ");
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;

    match input.trim().to_uppercase().as_str() {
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
                print!("Remove '{}' from database? [y/N]: ", f.filename);
                io::stdout().flush()?;
                let mut input = String::new();
                io::stdin().read_line(&mut input)?;
                if input.trim().to_lowercase() == "y" {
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

    print!("\nRemove orphaned sidecar records from database? [Y/n]: ");
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;

    if input.trim().to_lowercase() != "n" {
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

    print!("\nUpdate database with new hashes? [Y/n]: ");
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;

    if input.trim().to_lowercase() != "n" {
        let conn = lib.database_mut().connection();
        let tx = conn.transaction()?;
        for f in modified {
            // file mtime in UTC, the same source and offset import uses
            let modified_at = std::fs::metadata(&f.path)
                .and_then(|m| m.modified())
                .map(OffsetDateTime::from)
                .unwrap_or_else(|_| OffsetDateTime::now_utc());
            tx.execute(
                "UPDATE sidecars SET hash = ?1, modified_at = ?2 WHERE id = ?3",
                params![f.new_hash, modified_at.format(DB_DATE_FORMAT).unwrap(), f.id],
            )?;
        }
        tx.commit()?;
        println!("Updated {} sidecar records.", modified.len());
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
