use crate::photosort_core::database::Database;
use crate::photosort_core::error::{CopyFailures, PhotosortError, Result};
use crate::photosort_core::exif::{extract_metadata, require_exiftool, ExtractedMetadata};
use crate::photosort_core::media::{detect_media_type, ExifMetadata, MediaType};
use crate::photosort_core::prompt::ask;
use crate::photosort_core::sidecar::{find_sidecars, rename_sidecar_for_media};
use base64::{engine::general_purpose, Engine};
use exiftool::ExifTool;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use time::OffsetDateTime;
use walkdir::WalkDir;

thread_local! {
    static EXIFTOOL: RefCell<Option<ExifTool>> = const { RefCell::new(None) };
}

/// Shut down the cached exiftool processes on this thread and on every rayon worker.
///
/// Call after metadata extraction. Thread-local destructors never run on rayon
/// workers, so a skipped call leaves `-stay_open` exiftool processes orphaned.
pub(crate) fn release_exiftools() {
    EXIFTOOL.with(|cell| cell.borrow_mut().take());
    rayon::broadcast(|_| EXIFTOOL.with(|cell| cell.borrow_mut().take()));
}

/// Call [`release_exiftools`] when dropped, including on early returns.
pub(crate) struct ExiftoolGuard;

impl Drop for ExiftoolGuard {
    fn drop(&mut self) {
        release_exiftools();
    }
}

/// Filename suffix of in-progress copies. Scans and imports ignore these files.
pub(crate) const PARTIAL_SUFFIX: &str = ".photosort-partial";

static COPY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Check whether `path` is an unfinished copy left by [`copy_verified`].
pub(crate) fn is_partial(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().ends_with(PARTIAL_SUFFIX))
}

/// Copy `source` to `dest` through a temporary file in the same directory, checking that the
/// copied bytes match the stored hash `expected`. Keep the modification time.
///
/// A failed copy removes the temporary file and leaves `dest` untouched. Unless `replace` is
/// set, an existing `dest` is an error.
pub(crate) fn copy_verified(
    source: &Path,
    dest: &Path,
    expected: &str,
    replace: bool,
) -> io::Result<u64> {
    let tmp = dest.with_file_name(format!(
        ".{}-{}{}",
        std::process::id(),
        COPY_COUNTER.fetch_add(1, Ordering::Relaxed),
        PARTIAL_SUFFIX
    ));
    let result = copy_to_temp(source, &tmp, expected).and_then(|n| {
        if replace {
            fs::rename(&tmp, dest)?;
        } else {
            move_no_replace(&tmp, dest)?;
        }
        Ok(n)
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn copy_to_temp(source: &Path, tmp: &Path, expected: &str) -> io::Result<u64> {
    let copied = fs::copy(source, tmp)?;
    let actual = hash_file(tmp).map_err(io::Error::other)?;
    if !hash_matches(expected, &actual) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the content does not match its recorded hash",
        ));
    }
    let file = fs::File::open(tmp)?;
    if let Ok(modified) = fs::metadata(source).and_then(|m| m.modified()) {
        // some network file systems do not support setting times
        let _ = file.set_modified(modified);
    }
    match file.sync_all() {
        Err(e) if !matches!(e.kind(), io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput) => {
            Err(e)
        }
        _ => Ok(copied),
    }
}

/// Move `from` to `to` on the same file system, failing if `to` exists.
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => fs::remove_file(from),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        // hard links are unsupported on exFAT and many network shares
        Err(_) if fs::symlink_metadata(to).is_ok() => Err(io::ErrorKind::AlreadyExists.into()),
        Err(_) => fs::rename(from, to),
    }
}

/// Build the stored hash for the `n`th extra copy kept by "keep both" (n starts at 1).
fn alt_hash(hash: &str, n: usize) -> String {
    if n == 1 {
        format!("{}-alt", hash)
    } else {
        format!("{}-alt{}", hash, n)
    }
}

/// Check whether a stored media hash matches the actual content hash of its file.
/// Media kept by "keep both" store a synthetic `-alt` hash.
pub(crate) fn hash_matches(stored: &str, actual: &str) -> bool {
    stored
        .strip_prefix(actual)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("-alt"))
}

/// A media row whose content is the hash it was looked up by.
struct StoredCopy {
    id: i64,
    hash: String,
    relpath: String,
    filename: String,
}

impl StoredCopy {
    fn path(&self, root: &Path) -> PathBuf {
        root.join(&self.relpath).join(&self.filename)
    }
}

/// Find the media row for a content hash and its "keep both" copies, the plain row first.
fn find_stored_copies(conn: &Connection, hash: &str) -> Result<Vec<StoredCopy>> {
    // the range covers every hash starting with "<hash>-alt", and unlike LIKE it uses the index
    let mut stmt = conn.prepare_cached(
        "SELECT id, hash, relpath, filename FROM media
         WHERE hash = ?1 OR (hash >= ?1 || '-alt' AND hash < ?1 || '-alu')
         ORDER BY hash",
    )?;
    let rows = stmt.query_map(params![hash], |r| {
        Ok(StoredCopy {
            id: r.get(0)?,
            hash: r.get(1)?,
            relpath: r.get(2)?,
            filename: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// List the (filename, hash) of every sidecar recorded for a media row.
fn stored_sidecars(conn: &Connection, media_id: i64) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare_cached("SELECT filename, hash FROM sidecars WHERE media_id = ?1")?;
    let rows = stmt.query_map(params![media_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

const DB_FILE_NAME: &str = "library.db";

/// Date format for database storage.
pub const DB_DATE_FORMAT: &[time::format_description::FormatItem] = time::macros::format_description!(
    "[year]:[month]:[day] [hour]:[minute]:[second].[subsecond][offset_hour sign:mandatory]:[offset_minute]"
);

/// Date format for filesystem paths (YYYY/MM-DD).
pub const PATH_DATE_FORMAT: &[time::format_description::FormatItem] =
    time::macros::format_description!("[year]/[month]-[day]");

/// Name of the file in the library root that a changing photosort process holds locked.
pub(crate) const LOCK_FILE: &str = ".photosort.lock";

/// Lock a library against other photosort processes until the returned file is dropped.
/// The system also releases the lock if the process dies.
pub fn lock_library(root: &Path) -> Result<fs::File> {
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(PhotosortError::Library(format!(
                "another photosort is using {}. Wait for it to finish, then run this again",
                root.display()
            )));
        }
        // some network file systems have no locks
        Err(fs::TryLockError::Error(e)) => log::warn!("Could not lock {}: {}", root.display(), e),
    }
    Ok(file)
}

/// A library of photos and videos.
pub struct Library {
    root: PathBuf,
    db: Database,
}

/// Information about a file to be imported.
#[derive(Debug)]
struct ImportCandidate {
    source_path: PathBuf,
    hash: String,
    media_type: MediaType,
    file_size: u64,
    created_at: OffsetDateTime,
    filename: String,
    filetype: String,
    sidecars: Vec<SidecarCandidate>,
    /// Sidecars that exist but could not be read.
    unreadable_sidecars: usize,
    exif: ExifMetadata,
}

impl ImportCandidate {
    fn same_sidecars(&self, other: &Self) -> bool {
        let hashes = |c: &Self| c.sidecars.iter().map(|s| s.hash.clone()).collect::<HashSet<_>>();
        hashes(self) == hashes(other)
    }
}

#[derive(Debug, Clone)]
struct SidecarCandidate {
    source_path: PathBuf,
    filename: String,
    filetype: String,
    file_size: u64,
    hash: String,
    modified_at: OffsetDateTime,
}

/// File copy operation to be performed.
#[derive(Debug, Clone)]
struct FileCopy {
    source: PathBuf,
    destination: PathBuf,
    hash: String,
}

/// Work needed for source media that the library already records.
#[derive(Debug, Default)]
struct Repairs {
    /// Recorded media whose file is missing, and sidecars the library does not have.
    copies: Vec<FileCopy>,
    media_restored: usize,
    /// (media id, sidecar) rows to add. The sidecar filename is the library one.
    sidecar_rows: Vec<(i64, SidecarCandidate)>,
    /// Library paths of sidecars that hold different edits than the source.
    sidecar_conflicts: Vec<PathBuf>,
    planned: HashMap<String, String>,
}

impl Repairs {
    /// Queue a copy unless one with the same content is already queued for `destination`.
    /// Return false if different content is queued there.
    fn queue(&mut self, source: &Path, destination: PathBuf, hash: &str) -> bool {
        if let Some(planned) = self.planned.get(&claim_key(&destination)) {
            return planned == hash;
        }
        self.planned.insert(claim_key(&destination), hash.to_string());
        self.copies.push(FileCopy {
            source: source.to_path_buf(),
            destination,
            hash: hash.to_string(),
        });
        true
    }

    /// Plan restoring missing files of `copies` and adding sidecars that none of them has.
    fn plan(
        &mut self,
        conn: &Connection,
        root: &Path,
        copies: &[StoredCopy],
        candidate: &ImportCandidate,
    ) -> Result<()> {
        let mut recorded = Vec::new();
        for copy in copies {
            let path = copy.path(root);
            let queued = self.planned.contains_key(&claim_key(&path));
            if !path.exists() && !queued && self.queue(&candidate.source_path, path, &candidate.hash) {
                self.media_restored += 1;
            }
            for (name, hash) in stored_sidecars(conn, copy.id)? {
                recorded.push((root.join(&copy.relpath).join(name), hash));
            }
        }

        let primary = &copies[0];
        for sc in &candidate.sidecars {
            if let Some((path, _)) = recorded.iter().find(|(_, hash)| *hash == sc.hash) {
                if !path.exists() {
                    self.queue(&sc.source_path, path.clone(), &sc.hash);
                }
                continue;
            }
            let Some(name) = rename_sidecar_for_media(&sc.filename, &primary.filename) else {
                continue;
            };
            let dest = root.join(&primary.relpath).join(&name);
            let free = if dest.exists() {
                has_hash(&dest, &sc.hash)
            } else {
                self.queue(&sc.source_path, dest.clone(), &sc.hash)
            };
            let has_row = |(id, row): &(i64, SidecarCandidate)| *id == primary.id && row.filename == name;
            if self.sidecar_rows.iter().any(has_row) {
                continue;
            }
            if free {
                let row = SidecarCandidate { filename: name, ..sc.clone() };
                self.sidecar_rows.push((primary.id, row));
            } else {
                self.sidecar_conflicts.push(dest);
            }
        }
        Ok(())
    }
}

impl Library {
    /// Create a new library at the specified directory.
    pub fn create(dir: &Path) -> Result<Self> {
        if dir.exists() {
            if dir.join(DB_FILE_NAME).exists() {
                return Err(PhotosortError::LibraryExists(dir.to_path_buf()));
            }
        } else {
            fs::create_dir_all(dir)?;
        }

        // Create images and videos subdirectories
        fs::create_dir_all(dir.join("images"))?;
        fs::create_dir_all(dir.join("videos"))?;

        let db_path = dir.join(DB_FILE_NAME);
        let db = Database::new(&db_path)?;

        Ok(Library {
            root: dir.to_path_buf(),
            db,
        })
    }

    /// Open an existing library.
    pub fn open(dir: &Path) -> Result<Self> {
        if !dir.exists() {
            return Err(PhotosortError::LibraryNotFound(dir.to_path_buf()));
        }

        let db_path = dir.join(DB_FILE_NAME);
        if !db_path.exists() {
            return Err(PhotosortError::InvalidLibrary(dir.to_path_buf()));
        }

        let db = Database::new(&db_path)?;

        Ok(Library {
            root: dir.to_path_buf(),
            db,
        })
    }

    /// Get the library root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Get a reference to the database.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Get a mutable reference to the database.
    pub fn database_mut(&mut self) -> &mut Database {
        &mut self.db
    }

    /// Import media from a source directory.
    pub fn import(&mut self, source_dir: &Path, dry_run: bool) -> Result<ImportStats> {
        if !source_dir.exists() || !source_dir.is_dir() {
            return Err(PhotosortError::NotADirectory(source_dir.to_path_buf()));
        }
        require_exiftool()?;
        let _lock = if dry_run { None } else { Some(lock_library(&self.root)?) };

        log::info!("Phase 1: Scanning source directory {}", source_dir.display());

        // Collect all files
        let mut errors = 0usize;
        let files: Vec<PathBuf> = WalkDir::new(source_dir)
            .into_iter()
            .filter_map(|e| {
                e.inspect_err(|e| {
                    errors += 1;
                    log::warn!("Error reading source directory: {}", e);
                })
                .ok()
            })
            .filter(|e| e.file_type().is_file() && !is_partial(e.path()))
            .map(|e| e.into_path())
            .collect();

        let bar_style = ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta}) {msg}")
            .unwrap();

        let scan_bar = ProgressBar::new(files.len() as u64).with_style(bar_style.clone());
        scan_bar.set_message("Scanning files");

        // Process files in parallel to extract metadata
        let exiftools = ExiftoolGuard;
        let failed = AtomicU64::new(0);
        let candidates: Vec<ImportCandidate> = files
            .par_iter()
            .filter_map(|path| {
                let result = process_source_file(path);
                scan_bar.inc(1);
                match result {
                    Ok(Some(candidate)) => Some(candidate),
                    Ok(None) => None, // Not a media file
                    Err(e) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        log::warn!("Error processing {}: {}", path.display(), e);
                        None
                    }
                }
            })
            .collect();
        drop(exiftools);
        errors += failed.into_inner() as usize;
        errors += candidates.iter().map(|c| c.unreadable_sidecars).sum::<usize>();

        scan_bar.finish_with_message("Scan complete");

        log::info!("Found {} media files to process", candidates.len());

        // Deduplicate by hash, but handle sidecar conflicts interactively
        let mut unique_by_hash: HashMap<String, ImportCandidate> = HashMap::new();
        let mut duplicates_skipped = 0;
        let mut repairs = Repairs::default();

        for candidate in candidates {
            let copies = find_stored_copies(self.db.connection_ref(), &candidate.hash)?;
            if copies.first().is_some_and(|c| c.hash == candidate.hash) {
                repairs.plan(self.db.connection_ref(), &self.root, &copies, &candidate)?;
                duplicates_skipped += 1;
                log::debug!("Skipping duplicate (already in library): {}", candidate.filename);
                continue;
            }

            match unique_by_hash.entry(candidate.hash.clone()) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(candidate);
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    let existing = e.get_mut();

                    // Check if both have sidecars (potential edit conflict)
                    if existing.same_sidecars(&candidate) {
                        duplicates_skipped += 1;
                        log::debug!("Skipping duplicate media: {}", candidate.filename);
                    } else if !existing.sidecars.is_empty() && !candidate.sidecars.is_empty() {
                        match ask_duplicate(existing, &candidate)? {
                            DuplicateChoice::Second => {
                                *existing = candidate;
                                duplicates_skipped += 1;
                                log::info!("User chose to keep second file");
                            }
                            DuplicateChoice::Both => {
                                // a synthetic hash keeps the two rows separate
                                let mut n = 1;
                                let synthetic_hash = loop {
                                    let h = alt_hash(&candidate.hash, n);
                                    if !unique_by_hash.contains_key(&h) && !self.db.hash_exists(&h)? {
                                        break h;
                                    }
                                    n += 1;
                                };
                                let mut alt_candidate = candidate;
                                alt_candidate.hash = synthetic_hash.clone();
                                unique_by_hash.insert(synthetic_hash, alt_candidate);
                                log::info!("Keeping both files");
                            }
                            DuplicateChoice::First => {
                                duplicates_skipped += 1;
                                log::info!("User chose to keep first file");
                            }
                        }
                    } else if candidate.sidecars.is_empty() {
                        // Candidate has no sidecars, just skip it
                        duplicates_skipped += 1;
                        log::debug!("Skipping duplicate media (no sidecars): {}", candidate.filename);
                    } else {
                        // Existing has no sidecars but candidate does - merge sidecars
                        log::info!(
                            "Adding {} sidecars from {} to {}",
                            candidate.sidecars.len(),
                            candidate.filename,
                            existing.filename
                        );
                        existing.sidecars.extend(candidate.sidecars);
                        duplicates_skipped += 1;
                    }
                }
            }
        }

        let mut to_import: Vec<ImportCandidate> = unique_by_hash.into_values().collect();
        // stable ordering so collision suffixes are deterministic across runs
        to_import.sort_by(|a, b| a.source_path.cmp(&b.source_path));
        log::info!(
            "{} unique files to import ({} duplicates skipped)",
            to_import.len(),
            duplicates_skipped
        );

        if !repairs.sidecar_conflicts.is_empty() {
            println!(
                "\n[!] {} source sidecar(s) hold different edits than the library and were not imported. \
                 The library keeps:",
                repairs.sidecar_conflicts.len()
            );
            for path in &repairs.sidecar_conflicts {
                println!("  - {}", path.display());
            }
        }

        if dry_run {
            println!("\n[DRY RUN] Would import:");
            let mut images = 0;
            let mut videos = 0;
            for c in &to_import {
                match c.media_type {
                    MediaType::Image => images += 1,
                    MediaType::Video => videos += 1,
                }
            }
            println!("  {} images", images);
            println!("  {} videos", videos);
            println!("  {} sidecars", to_import.iter().map(|c| c.sidecars.len()).sum::<usize>());
            println!("  {} sidecars for media already in the library", repairs.sidecar_rows.len());
            println!("  {} missing library files to restore", repairs.media_restored);
            return Ok(ImportStats { duplicates_skipped, errors, ..Default::default() });
        }

        // Phase 2: Copy files first
        log::info!("Phase 2: Copying files to library");

        let mut file_copies: Vec<FileCopy> = repairs.copies;
        let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());

        // Destination paths claimed by this import, mapped to the source that claimed them.
        // A claim by the same source is a genuinely shared file (e.g. one sidecar serving
        // both the JPG and the DNG); a claim by a different source is a collision.
        let mut claimed: HashMap<String, PathBuf> = file_copies
            .iter()
            .map(|fc| (claim_key(&fc.destination), fc.source.clone()))
            .collect();
        // paths of recorded files stay reserved while the file is missing
        let recorded = self.recorded_paths()?;
        let mut renamed = 0usize;

        for candidate in &mut to_import {
            let rel_path = format!(
                "{}/{}",
                candidate.media_type.folder_name(),
                candidate.created_at.format(PATH_DATE_FORMAT).unwrap()
            );
            let dest_dir = self.root.join(&rel_path);

            let original_filename = candidate.filename.clone();
            let stem = file_stem_of(&original_filename);
            let ext = extension_of(&original_filename);

            // Find the smallest suffix for which the media file and every one of its
            // sidecars can be placed without displacing an unrelated file. Media and
            // sidecars are renamed together so editors keep finding the pair.
            let mut suffix = 0usize;
            let (media_name, sidecar_names) = loop {
                let new_stem = if suffix == 0 {
                    stem.to_string()
                } else {
                    format!("{}-{}", stem, suffix)
                };
                let media_name = join_stem_ext(&new_stem, &ext);
                let sidecar_names: Vec<String> = candidate
                    .sidecars
                    .iter()
                    .map(|sc| join_stem_ext(&new_stem, &extension_of(&sc.filename)))
                    .collect();

                let mut available = name_available(
                    &dest_dir,
                    &media_name,
                    &candidate.source_path,
                    &candidate.hash,
                    &claimed,
                    &recorded,
                );
                if available {
                    for (sc, name) in candidate.sidecars.iter().zip(&sidecar_names) {
                        if !name_available(&dest_dir, name, &sc.source_path, &sc.hash, &claimed, &recorded) {
                            available = false;
                            break;
                        }
                    }
                }

                if available {
                    break (media_name, sidecar_names);
                }
                suffix += 1;
            };

            if media_name != original_filename {
                renamed += 1;
                log::warn!(
                    "{} would collide with a different file in {}, importing as {}",
                    original_filename,
                    rel_path,
                    media_name
                );
            }

            claim(
                &mut claimed,
                &mut file_copies,
                &dest_dir,
                &media_name,
                &candidate.source_path,
                &candidate.hash,
            );
            candidate.filename = media_name;

            for (sc, name) in candidate.sidecars.iter_mut().zip(sidecar_names) {
                claim(
                    &mut claimed,
                    &mut file_copies,
                    &dest_dir,
                    &name,
                    &sc.source_path,
                    &sc.hash,
                );
                sc.filename = name;
            }
        }

        if renamed > 0 {
            println!(
                "\n[!] {} file(s) renamed with a numeric suffix: a different file already \
                 occupies the same library path (nothing was overwritten).",
                renamed
            );
        }

        let to_import = to_import;

        // Perform copies
        let copy_bar = ProgressBar::new(file_copies.len() as u64).with_style(bar_style.clone());
        copy_bar.set_message("Copying files");

        let copy_failures = Mutex::new(CopyFailures::new());

        file_copies.par_iter().for_each(|fc| {
            // Create parent directory
            if let Some(parent) = fc.destination.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    copy_failures.lock().unwrap().add(
                        fc.source.clone(),
                        fc.destination.clone(),
                        e,
                    );
                    copy_bar.inc(1);
                    return;
                }
            }

            // Copy file
            if let Err(e) = copy_verified(&fc.source, &fc.destination, &fc.hash, false) {
                copy_failures.lock().unwrap().add(
                    fc.source.clone(),
                    fc.destination.clone(),
                    e,
                );
            }
            copy_bar.inc(1);
        });

        copy_bar.finish_with_message("Copy complete");

        let failures = copy_failures.into_inner().unwrap();
        if !failures.is_empty() {
            log::error!("{} files failed to copy", failures.len());
            return Err(PhotosortError::CopyFailed(failures));
        }

        // Phase 3: Update database (only after successful copies)
        log::info!("Phase 3: Updating database");

        let conn = self.db.connection();
        let tx = conn.transaction()?;

        let mut images_imported = 0;
        let mut videos_imported = 0;
        let mut sidecars_imported = 0;

        for candidate in &to_import {
            let rel_path = format!(
                "{}/{}",
                candidate.media_type.folder_name(),
                candidate.created_at.format(PATH_DATE_FORMAT).unwrap()
            );

            let created_at_str = candidate.created_at.format(DB_DATE_FORMAT).unwrap();
            let imported_at_str = now.format(DB_DATE_FORMAT).unwrap();

            tx.execute(
                "INSERT INTO media (hash, filename, relpath, media_type, filetype, file_size, created_at, imported_at,
                                    camera_make, camera_model, lens, focal_length, aperture, shutter_speed, iso, gps_lat, gps_lon)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    candidate.hash,
                    candidate.filename,
                    rel_path,
                    candidate.media_type.as_str(),
                    candidate.filetype,
                    candidate.file_size as i64,
                    created_at_str,
                    imported_at_str,
                    candidate.exif.camera_make,
                    candidate.exif.camera_model,
                    candidate.exif.lens,
                    candidate.exif.focal_length,
                    candidate.exif.aperture,
                    candidate.exif.shutter_speed,
                    candidate.exif.iso,
                    candidate.exif.gps_lat,
                    candidate.exif.gps_lon,
                ],
            )?;

            let media_id = tx.last_insert_rowid();

            match candidate.media_type {
                MediaType::Image => images_imported += 1,
                MediaType::Video => videos_imported += 1,
            }

            // Insert sidecars
            for sidecar in &candidate.sidecars {
                sidecars_imported += insert_sidecar(&tx, media_id, sidecar, false)?;
            }
        }

        for (media_id, sidecar) in &repairs.sidecar_rows {
            sidecars_imported += insert_sidecar(&tx, *media_id, sidecar, true)?;
        }

        tx.commit()?;

        log::info!(
            "Import complete: {} images, {} videos, {} sidecars",
            images_imported,
            videos_imported,
            sidecars_imported
        );

        Ok(ImportStats {
            images_imported,
            videos_imported,
            sidecars_imported,
            duplicates_skipped,
            media_restored: repairs.media_restored,
            errors,
        })
    }

    /// Get the claim keys of every media and sidecar path in the database.
    fn recorded_paths(&self) -> Result<HashSet<String>> {
        let mut stmt = self.db.connection_ref().prepare(
            "SELECT relpath, filename FROM media
             UNION
             SELECT m.relpath, s.filename FROM sidecars s JOIN media m ON s.media_id = m.id",
        )?;
        let rows = stmt.query_map([], |r| {
            let dir = self.root.join(r.get::<_, String>(0)?);
            Ok(claim_key(&dir.join(r.get::<_, String>(1)?)))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

enum DuplicateChoice {
    First,
    Second,
    Both,
}

/// Ask which of two identical media with different sidecars to keep. Keep both at end of
/// input, since that discards nothing.
fn ask_duplicate(first: &ImportCandidate, second: &ImportCandidate) -> Result<DuplicateChoice> {
    println!("\nDuplicate media with different edits detected:");
    for (i, candidate) in [first, second].iter().enumerate() {
        println!(
            "  {}. {} ({} sidecars)",
            i + 1,
            candidate.source_path.display(),
            candidate.sidecars.len()
        );
        for sc in &candidate.sidecars {
            println!("     - {}", sc.filename);
        }
    }
    println!("\nOptions:");
    println!("  [1] Keep first only (discard second and its edits)");
    println!("  [2] Keep second only (discard first and its edits)");
    println!("  [B] Keep both (import both files with their respective edits)");
    loop {
        let Some(answer) = ask("Choice [1/2/B]: ")? else {
            println!("No input, keeping both.");
            return Ok(DuplicateChoice::Both);
        };
        match answer.to_uppercase().as_str() {
            "1" => return Ok(DuplicateChoice::First),
            "2" => return Ok(DuplicateChoice::Second),
            "B" => return Ok(DuplicateChoice::Both),
            _ => println!("Enter 1, 2, or B."),
        }
    }
}

/// Insert a sidecar row. An existing row with the same filename is kept unless `replace` is set.
fn insert_sidecar(
    conn: &Connection,
    media_id: i64,
    sidecar: &SidecarCandidate,
    replace: bool,
) -> Result<usize> {
    let sql = format!(
        "INSERT OR {} INTO sidecars (media_id, filename, filetype, file_size, hash, modified_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        if replace { "REPLACE" } else { "IGNORE" }
    );
    Ok(conn.execute(
        &sql,
        params![
            media_id,
            sidecar.filename,
            sidecar.filetype,
            sidecar.file_size as i64,
            sidecar.hash,
            sidecar.modified_at.format(DB_DATE_FORMAT).unwrap(),
        ],
    )?)
}

fn file_stem_of(filename: &str) -> String {
    Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| filename.to_string())
}

fn extension_of(filename: &str) -> String {
    Path::new(filename)
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn join_stem_ext(stem: &str, ext: &str) -> String {
    if ext.is_empty() {
        stem.to_string()
    } else {
        format!("{}.{}", stem, ext)
    }
}

/// Key for the claimed-destination map. Case-folded because the default macOS file
/// system treats names that differ only in case as the same file.
fn claim_key(dest: &Path) -> String {
    dest.to_string_lossy().to_lowercase()
}

/// Check whether `name` can be written in `dest_dir` on behalf of `source`, whose content
/// hash is `hash`. It is available if it is unclaimed and holds that content, if it is absent
/// and not in `recorded`, or if the same source already claimed it.
fn name_available(
    dest_dir: &Path,
    name: &str,
    source: &Path,
    hash: &str,
    claimed: &HashMap<String, PathBuf>,
    recorded: &HashSet<String>,
) -> bool {
    let dest = dest_dir.join(name);
    let key = claim_key(&dest);
    match claimed.get(&key) {
        Some(existing) => existing == source,
        None if dest.exists() => has_hash(&dest, hash),
        None => !recorded.contains(&key),
    }
}

/// Check whether the file at `path` has content hash `hash`. A read error counts as no.
fn has_hash(path: &Path, hash: &str) -> bool {
    hash_file(path).is_ok_and(|h| h == hash)
}

/// Record a claim on a destination, queueing a copy unless the same source already claimed it
/// or the destination already holds the content.
fn claim(
    claimed: &mut HashMap<String, PathBuf>,
    file_copies: &mut Vec<FileCopy>,
    dest_dir: &Path,
    name: &str,
    source: &Path,
    hash: &str,
) {
    let destination = dest_dir.join(name);
    let key = claim_key(&destination);
    if claimed.contains_key(&key) {
        return;
    }
    claimed.insert(key, source.to_path_buf());
    // copying over an identical file is wasted work, and truncates it when source is the destination
    if destination.exists() && has_hash(&destination, hash) {
        return;
    }
    file_copies.push(FileCopy {
        source: source.to_path_buf(),
        destination,
        hash: hash.to_string(),
    });
}

/// Process a source file and return import candidate if it's a media file.
fn process_source_file(path: &Path) -> Result<Option<ImportCandidate>> {
    // Detect media type
    let media_type = match detect_media_type(path) {
        Some(mt) => mt,
        None => return Ok(None), // Not a media file
    };

    // Get file info
    let metadata = fs::metadata(path)?;
    let file_size = metadata.len();

    // Calculate hash
    let hash = hash_file(path)?;

    let extracted = read_metadata(path, media_type)?;

    let filename = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let filetype = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_uppercase();

    // Find sidecars
    let (sidecars, unreadable_sidecars) = read_sidecars(path);

    Ok(Some(ImportCandidate {
        source_path: path.to_path_buf(),
        hash,
        media_type,
        file_size,
        created_at: extracted.created_at,
        filename,
        filetype,
        sidecars,
        unreadable_sidecars,
        exif: extracted.exif,
    }))
}

/// Extract metadata with this thread's exiftool process, restarting it once if it has died.
fn read_metadata(path: &Path, media_type: MediaType) -> Result<ExtractedMetadata> {
    EXIFTOOL.with(|cell| {
        let mut slot = cell.borrow_mut();
        let mut attempt = || {
            let mut exiftool = match slot.take() {
                Some(exiftool) => exiftool,
                None => ExifTool::new().map_err(|e| PhotosortError::Exiftool(e.to_string()))?,
            };
            let extracted = extract_metadata(&mut exiftool, path, media_type)?;
            *slot = Some(exiftool);
            Ok(extracted)
        };
        attempt().or_else(|_: PhotosortError| attempt())
    })
}

/// Read the sidecars of a media file. Return them with the number that could not be read.
fn read_sidecars(media_path: &Path) -> (Vec<SidecarCandidate>, usize) {
    let mut sidecars = Vec::new();
    let mut unreadable = 0;
    for path in find_sidecars(media_path) {
        match process_sidecar(&path) {
            Ok(sc) => sidecars.push(sc),
            Err(e) => {
                unreadable += 1;
                log::warn!("Error reading sidecar {}: {}", path.display(), e);
            }
        }
    }
    (sidecars, unreadable)
}

/// Register a media file that already lives in the library tree into the database,
/// at its current relative path (the file is not moved). Also registers its sidecars.
/// Returns (media_added, sidecars_added). Used by `scan` to self-heal untracked files.
///
/// If the hash is already registered and that file is missing, the row and its sidecars are
/// moved to this path. If that file still exists, this file is registered as a separate copy
/// when it has edits of its own, and otherwise registration fails.
pub(crate) fn register_inplace_file(
    tx: &rusqlite::Connection,
    root: &Path,
    path: &Path,
    imported_at_str: &str,
) -> Result<(u64, u64)> {
    let mut candidate = match process_source_file(path)? {
        Some(c) => c,
        None => return Ok((0, 0)),
    };

    let rel_dir = path
        .parent()
        .and_then(|p| p.strip_prefix(root).ok())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let created_at_str = candidate.created_at.format(DB_DATE_FORMAT).unwrap();

    let copies = find_stored_copies(tx, &candidate.hash)?;
    let moved = copies
        .iter()
        .filter(|c| !c.path(root).exists())
        .max_by_key(|c| c.filename == candidate.filename);
    if let Some(copy) = moved {
        move_sidecars(tx, root, copy, &rel_dir, &candidate.filename)?;
        tx.execute(
            "UPDATE media SET relpath = ?1, filename = ?2 WHERE id = ?3",
            params![rel_dir, candidate.filename, copy.id],
        )?;
        log::info!("{}/{} moved to {}/{}", copy.relpath, copy.filename, rel_dir, candidate.filename);
        candidate.hash = copy.hash.clone();
        candidate.sidecars = read_sidecars(path).0;
    } else if let Some(copy) = copies.first() {
        let mut known = HashSet::new();
        for c in &copies {
            known.extend(stored_sidecars(tx, c.id)?.into_iter().map(|(_, hash)| hash));
        }
        if candidate.sidecars.iter().all(|sc| known.contains(&sc.hash)) {
            return Err(PhotosortError::Conflict(format!(
                "duplicate of {}/{}, already in the library",
                copy.relpath, copy.filename
            )));
        }
        candidate.hash = (1..)
            .map(|n| alt_hash(&candidate.hash, n))
            .find(|h| copies.iter().all(|c| c.hash != *h))
            .unwrap();
    }

    let media_added = tx.execute(
        "INSERT OR IGNORE INTO media (hash, filename, relpath, media_type, filetype, file_size, created_at, imported_at,
                            camera_make, camera_model, lens, focal_length, aperture, shutter_speed, iso, gps_lat, gps_lon)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            candidate.hash,
            candidate.filename,
            rel_dir,
            candidate.media_type.as_str(),
            candidate.filetype,
            candidate.file_size as i64,
            created_at_str,
            imported_at_str,
            candidate.exif.camera_make,
            candidate.exif.camera_model,
            candidate.exif.lens,
            candidate.exif.focal_length,
            candidate.exif.aperture,
            candidate.exif.shutter_speed,
            candidate.exif.iso,
            candidate.exif.gps_lat,
            candidate.exif.gps_lon,
        ],
    )? as u64
        + moved.is_some() as u64;

    let media_id: i64 = tx.query_row(
        "SELECT id FROM media WHERE hash = ?1",
        params![candidate.hash],
        |r| r.get(0),
    )?;

    let mut sidecars_added = 0u64;
    for sc in &candidate.sidecars {
        sidecars_added += insert_sidecar(tx, media_id, sc, false)? as u64;
    }

    Ok((media_added, sidecars_added))
}

/// Register a sidecar that already lives next to its media. Return the number of rows added.
pub(crate) fn register_sidecar(conn: &Connection, media_id: i64, path: &Path) -> Result<usize> {
    insert_sidecar(conn, media_id, &process_sidecar(path)?, false)
}

/// Make the sidecars of `media` follow it to its new folder and filename, on disk and in the
/// database. A sidecar that another media also uses is copied instead of moved.
fn move_sidecars(
    conn: &Connection,
    root: &Path,
    media: &StoredCopy,
    new_relpath: &str,
    new_filename: &str,
) -> Result<()> {
    for (old_name, _) in stored_sidecars(conn, media.id)? {
        let Some(new_name) = rename_sidecar_for_media(&old_name, new_filename) else {
            continue;
        };
        let old_path = root.join(&media.relpath).join(&old_name);
        let new_path = root.join(new_relpath).join(&new_name);
        if !new_path.exists() && old_path.is_file() {
            let shared: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sidecars s JOIN media m ON s.media_id = m.id
                 WHERE m.relpath = ?1 AND s.filename = ?2 AND m.id != ?3)",
                params![media.relpath, old_name, media.id],
                |r| r.get(0),
            )?;
            if shared {
                copy_verified(&old_path, &new_path, &hash_file(&old_path)?, false)?;
            } else {
                move_no_replace(&old_path, &new_path)?;
            }
            println!("  sidecar {} followed its media to {}/{}", old_name, new_relpath, new_name);
        }
        if new_path.exists() {
            conn.execute(
                "UPDATE OR REPLACE sidecars SET filename = ?1 WHERE media_id = ?2 AND filename = ?3",
                params![new_name, media.id, old_name],
            )?;
        }
    }
    Ok(())
}

/// Process a sidecar file.
fn process_sidecar(path: &Path) -> Result<SidecarCandidate> {
    let metadata = fs::metadata(path)?;
    let file_size = metadata.len();
    let modified_at = metadata
        .modified()
        .map(OffsetDateTime::from)
        .unwrap_or_else(|_| OffsetDateTime::now_utc());

    let hash = hash_file(path)?;

    let filename = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let filetype = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_uppercase();

    Ok(SidecarCandidate {
        source_path: path.to_path_buf(),
        filename,
        filetype,
        file_size,
        hash,
        modified_at,
    })
}

/// Calculate SHA256 hash of a file, returned as base64.
pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)?;
    let hash = hasher.finalize();
    Ok(general_purpose::STANDARD.encode(hash))
}

/// Statistics from an import operation.
#[derive(Debug, Default)]
pub struct ImportStats {
    pub images_imported: usize,
    pub videos_imported: usize,
    pub sidecars_imported: usize,
    pub duplicates_skipped: usize,
    /// Library files that were recorded but missing, copied again from the source.
    pub media_restored: usize,
    /// Source files, sidecars, or directories that could not be read.
    pub errors: usize,
}

impl std::fmt::Display for ImportStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} images, {} videos, {} sidecars imported ({} duplicates skipped)",
            self.images_imported,
            self.videos_imported,
            self.sidecars_imported,
            self.duplicates_skipped
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_matches() {
        assert!(hash_matches("abc=", "abc="));
        assert!(hash_matches(&alt_hash("abc=", 1), "abc="));
        assert!(hash_matches(&alt_hash("abc=", 3), "abc="));
        assert!(!hash_matches("abc=", "abd="));
        assert!(!hash_matches("abc=x", "abc="));
    }

    #[test]
    fn test_copy_verified() {
        let dir = assert_fs::TempDir::new().unwrap();
        let source = dir.path().join("in.jpg");
        let dest = dir.path().join("out.jpg");
        assert!(copy_verified(&source, &dest, "", false).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        fs::write(&source, b"data").unwrap();
        let hash = hash_file(&source).unwrap();
        assert!(copy_verified(&source, &dest, "wrong", false).is_err());
        assert!(!dest.exists());

        fs::write(&dest, b"other").unwrap();
        assert!(copy_verified(&source, &dest, &hash, false).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"other");
        copy_verified(&source, &dest, &hash, true).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"data");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
