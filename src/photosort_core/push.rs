use crate::photosort_core::error::{PhotosortError, Result};
use crate::photosort_core::import::{copy_atomic, hash_file, Library, DB_DATE_FORMAT};
use crate::photosort_core::sidecar::rename_sidecar_for_media;
use rusqlite::{params, Connection};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use time::OffsetDateTime;

/// Result of a push operation.
#[derive(Debug)]
pub struct PushResult {
    pub files_pushed: usize,
    pub sidecars_pushed: usize,
    pub bytes_transferred: u64,
    pub conflicts_resolved: usize,
    pub skipped: usize,
    /// New media skipped because a different file already occupies the same remote path.
    pub media_conflicts: usize,
}

/// A detected conflict between local and remote sidecars.
#[derive(Debug)]
pub struct SidecarConflict {
    pub media_hash: String,
    pub media_filename: String,
    pub sidecar_filename: String,
    pub local_modified: String,
    pub local_size: i64,
    pub remote_modified: String,
    pub remote_size: i64,
    pub local_path: PathBuf,
    pub remote_path: PathBuf,
    /// Remote media folder, which can differ from the local one.
    pub remote_relpath: String,
    /// Sidecar filename on the remote, derived from the remote media filename.
    pub remote_sidecar_filename: String,
}

/// A local sidecar to copy onto an existing remote media.
struct SidecarPush<'a> {
    hash: &'a str,
    local: &'a SidecarInfo,
    remote_relpath: &'a str,
    remote_filename: String,
}

/// Resolution choice for a conflict.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConflictResolution {
    UseLocal,
    UseRemote,
    Skip,
}

/// Remote library info.
#[derive(Debug)]
pub struct RemoteLibrary {
    /// The path to the remote library (either mounted or ssh:host:path)
    pub path: String,
    /// Whether this is an SSH remote
    pub is_ssh: bool,
    /// The actual filesystem path (for mounted paths) or temp path for DB
    pub local_path: Option<PathBuf>,
}

impl RemoteLibrary {
    /// Parse a remote path string into a RemoteLibrary.
    /// Supports:
    /// - Local/mounted paths: /Volumes/NAS/photos
    /// - SSH paths: user@host:/path/to/library
    pub fn parse(remote_str: &str) -> Result<Self> {
        if remote_str.contains(':') && !remote_str.starts_with('/') {
            // SSH remote: user@host:/path
            Ok(RemoteLibrary {
                path: remote_str.to_string(),
                is_ssh: true,
                local_path: None,
            })
        } else {
            // Local/mounted path
            let path = PathBuf::from(remote_str);
            if !path.exists() {
                return Err(PhotosortError::Library(format!(
                    "Remote path does not exist: {}",
                    remote_str
                )));
            }
            Ok(RemoteLibrary {
                path: remote_str.to_string(),
                is_ssh: false,
                local_path: Some(path),
            })
        }
    }

    /// Check if this is a valid photosort library.
    pub fn is_valid_library(&self) -> Result<bool> {
        if self.is_ssh {
            // For SSH, check if library.db exists on remote
            let output = Command::new("ssh")
                .arg(self.get_ssh_host())
                .arg(format!(
                "test -f {} && echo yes",
                shell_quote(&format!("{}/library.db", self.get_ssh_path()))
            ))
                .output()?;
            Ok(output.status.success()
                && String::from_utf8_lossy(&output.stdout).trim() == "yes")
        } else {
            // For local path, check directly
            let db_path = self.local_path.as_ref().unwrap().join("library.db");
            Ok(db_path.exists())
        }
    }

    /// Get SSH host from path (e.g., "user@host" from "user@host:/path")
    fn get_ssh_host(&self) -> &str {
        self.path.split(':').next().unwrap_or("")
    }

    /// Get SSH path from path (e.g., "/path" from "user@host:/path")
    fn get_ssh_path(&self) -> &str {
        self.path.split(':').nth(1).unwrap_or("")
    }

    /// Get the database for comparison.
    /// For SSH remotes, this copies the DB locally first.
    pub fn get_database_path(&self) -> Result<PathBuf> {
        if self.is_ssh {
            // Copy remote DB to temp location
            let temp_dir = std::env::temp_dir();
            // per-process name so concurrent pushes do not share a scratch DB
            let temp_db = temp_dir.join(format!(
                "photosort_remote_library_{}.db",
                std::process::id()
            ));

            let remote_db = format!("{}:{}/library.db", self.get_ssh_host(), self.get_ssh_path());
            let status = Command::new("scp")
                .arg(&remote_db)
                .arg(&temp_db)
                .status()?;

            if !status.success() {
                return Err(PhotosortError::Remote(
                    "Failed to copy remote database".to_string(),
                ));
            }

            Ok(temp_db)
        } else {
            Ok(self.local_path.as_ref().unwrap().join("library.db"))
        }
    }
}

/// Delete the wrapped file when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Media info from a library database.
#[derive(Debug)]
struct MediaInfo {
    hash: String,
    filename: String,
    relpath: String,
}

/// Sidecar info from a library database.
#[derive(Debug)]
struct SidecarInfo {
    filename: String,
    modified_at: String,
    file_size: i64,
}

/// Push local library to remote library.
pub fn push(
    lib: &mut Library,
    remote_str: &str,
    dry_run: bool,
) -> Result<PushResult> {
    let remote = RemoteLibrary::parse(remote_str)?;

    // Validate remote is a photosort library
    if !remote.is_valid_library()? {
        return Err(PhotosortError::Library(format!(
            "Remote path is not a valid photosort library: {}",
            remote_str
        )));
    }

    println!(
        "{}Pushing {} -> {}",
        if dry_run { "[DRY RUN] " } else { "" },
        lib.root().display(),
        remote_str
    );

    // Get remote database for comparison
    let remote_db_path = remote.get_database_path()?;
    // declared before the connection so the file is removed after the connection closes
    let _temp_db = remote.is_ssh.then(|| TempFile(remote_db_path.clone()));
    // fingerprint of the downloaded remote DB, to detect remote writes before uploading it back
    let remote_db_cksum = if remote.is_ssh {
        Some(local_cksum(&remote_db_path)?)
    } else {
        None
    };
    let remote_conn = rusqlite::Connection::open(&remote_db_path)?;

    // Build maps of what exists in each library
    let local_media = get_media_map(lib.database().connection_ref())?;
    let remote_media = get_media_map(&remote_conn)?;

    let local_sidecars = get_sidecar_map(lib.database().connection_ref())?;
    let remote_sidecars = get_sidecar_map(&remote_conn)?;

    // Paths already occupied on the remote, used to avoid overwriting a different
    // file that happens to share a date-folder and filename (e.g. camera file-number reuse).
    let remote_paths = get_path_set(&remote_conn)?;

    // Categorize files
    let mut new_media: Vec<&MediaInfo> = Vec::new();
    let mut sidecar_updates: Vec<SidecarPush> = Vec::new();
    let mut conflicts: Vec<SidecarConflict> = Vec::new();

    for (hash, local_info) in &local_media {
        if !remote_media.contains_key(hash) {
            // New media - doesn't exist on remote
            new_media.push(local_info);
        } else {
            // Media exists on both - check sidecars. The remote copy can live under a
            // different folder or name, so sidecars are placed relative to the remote media.
            let remote_info = &remote_media[hash];
            if let Some(local_scs) = local_sidecars.get(hash) {
                let remote_scs = remote_sidecars.get(hash);

                for (sc_name, local_sc) in local_scs {
                    let remote_name = rename_sidecar_for_media(sc_name, &remote_info.filename)
                        .unwrap_or_else(|| sc_name.clone());
                    let update = SidecarPush {
                        hash: hash.as_str(),
                        local: local_sc,
                        remote_relpath: &remote_info.relpath,
                        remote_filename: remote_name.clone(),
                    };
                    if let Some(remote_scs_map) = remote_scs {
                        if let Some(remote_sc) = remote_scs_map.get(&remote_name) {
                            // Sidecar exists on both - compare timestamps
                            let order =
                                compare_modified(&local_sc.modified_at, &remote_sc.modified_at);
                            if order == Some(Ordering::Greater) {
                                // Local is newer - push sidecar
                                sidecar_updates.push(update);
                            } else if order != Some(Ordering::Equal) {
                                // Remote is newer or the order is unknown - CONFLICT
                                conflicts.push(SidecarConflict {
                                    media_hash: hash.clone(),
                                    media_filename: local_info.filename.clone(),
                                    sidecar_filename: sc_name.clone(),
                                    local_modified: local_sc.modified_at.clone(),
                                    local_size: local_sc.file_size,
                                    remote_modified: remote_sc.modified_at.clone(),
                                    remote_size: remote_sc.file_size,
                                    local_path: lib
                                        .root()
                                        .join(&local_info.relpath)
                                        .join(sc_name),
                                    remote_path: if remote.is_ssh {
                                        PathBuf::from(format!(
                                            "{}/{}",
                                            remote_info.relpath, remote_name
                                        ))
                                    } else {
                                        remote
                                            .local_path
                                            .as_ref()
                                            .unwrap()
                                            .join(&remote_info.relpath)
                                            .join(&remote_name)
                                    },
                                    remote_relpath: remote_info.relpath.clone(),
                                    remote_sidecar_filename: remote_name,
                                });
                            }
                            // Same timestamp - already in sync, skip
                        } else {
                            // Sidecar doesn't exist on remote - push it
                            sidecar_updates.push(update);
                        }
                    } else {
                        // No sidecars on remote for this media - push it
                        sidecar_updates.push(update);
                    }
                }
            }
        }
    }

    // Report what we found
    println!("\n─────────────────────────────────");
    println!("Push Summary:");
    println!("  New media:        {}", new_media.len());
    println!("  Sidecar updates:  {}", sidecar_updates.len());
    println!("  Conflicts:        {}", conflicts.len());
    println!("─────────────────────────────────\n");

    // New media are placed at their local relpath/filename. Skip any whose media or sidecar
    // path is already taken on the remote by a different file.
    let clashes = find_clashes(lib, &remote, &remote_paths, &new_media, &local_sidecars)?;
    let is_clash = |m: &MediaInfo| {
        new_media_targets(lib.root(), m, &local_sidecars)
            .iter()
            .any(|(rel, _)| clashes.contains(&rel.to_lowercase()))
    };

    if new_media.is_empty() && sidecar_updates.is_empty() && conflicts.is_empty() {
        println!("Everything is in sync. Nothing to push.");
        return Ok(PushResult {
            files_pushed: 0,
            sidecars_pushed: 0,
            bytes_transferred: 0,
            conflicts_resolved: 0,
            skipped: 0,
            media_conflicts: 0,
        });
    }

    // Handle conflicts interactively
    // keyed by (media hash, sidecar filename): sidecar names are only unique per media
    let mut conflict_resolutions: HashMap<(String, String), ConflictResolution> = HashMap::new();
    let mut all_local = false;
    let mut all_skip = false;

    if !conflicts.is_empty() && !dry_run {
        println!("Conflicts detected:\n");

        for conflict in &conflicts {
            if all_local {
                conflict_resolutions.insert(conflict_key(conflict), ConflictResolution::UseLocal);
                continue;
            }
            if all_skip {
                conflict_resolutions.insert(conflict_key(conflict), ConflictResolution::Skip);
                continue;
            }

            println!("Conflict for {} ({}):", conflict.media_filename, conflict.sidecar_filename);
            println!(
                "  Local:  modified {} ({} bytes)",
                conflict.local_modified, conflict.local_size
            );
            println!(
                "  Remote: modified {} ({} bytes)",
                conflict.remote_modified, conflict.remote_size
            );
            println!("\n  [L]ocal wins  [R]emote wins  [S]kip  [A]ll-local  [N]one (skip all)");
            print!("  Choice: ");
            io::stdout().flush()?;

            let mut input = String::new();
            io::stdin().read_line(&mut input)?;

            match input.trim().to_uppercase().as_str() {
                "L" => {
                    conflict_resolutions.insert(conflict_key(conflict), ConflictResolution::UseLocal);
                }
                "R" => {
                    conflict_resolutions.insert(conflict_key(conflict), ConflictResolution::UseRemote);
                }
                "A" => {
                    all_local = true;
                    conflict_resolutions.insert(conflict_key(conflict), ConflictResolution::UseLocal);
                }
                "N" => {
                    all_skip = true;
                    conflict_resolutions.insert(conflict_key(conflict), ConflictResolution::Skip);
                }
                _ => {
                    conflict_resolutions.insert(conflict_key(conflict), ConflictResolution::Skip);
                }
            }
            println!();
        }
    }

    if dry_run {
        // In dry run mode, just report what would happen
        if !new_media.is_empty() {
            println!("Would push {} new media files:", new_media.len());
            for media in new_media.iter().take(10) {
                println!("  - {}/{}", media.relpath, media.filename);
            }
            if new_media.len() > 10 {
                println!("  ... and {} more", new_media.len() - 10);
            }
        }

        let collisions: Vec<_> = new_media.iter().filter(|m| is_clash(m)).collect();
        if !collisions.is_empty() {
            println!(
                "\n[!] {} of these would be SKIPPED: a different file already occupies the same remote path:",
                collisions.len()
            );
            for m in collisions.iter().take(10) {
                println!("  - {}/{}", m.relpath, m.filename);
            }
        }

        if !sidecar_updates.is_empty() {
            println!("\nWould update {} sidecars:", sidecar_updates.len());
            for update in sidecar_updates.iter().take(10) {
                println!("  - {}/{}", update.remote_relpath, update.remote_filename);
            }
            if sidecar_updates.len() > 10 {
                println!("  ... and {} more", sidecar_updates.len() - 10);
            }
        }

        if !conflicts.is_empty() {
            println!("\n{} conflicts would need resolution", conflicts.len());
        }

        return Ok(PushResult {
            files_pushed: 0,
            sidecars_pushed: 0,
            bytes_transferred: 0,
            conflicts_resolved: 0,
            skipped: 0,
            media_conflicts: 0,
        });
    }

    // Actually push files
    let mut files_pushed = 0;
    let mut sidecars_pushed = 0;
    let mut bytes_transferred = 0u64;
    let mut conflicts_resolved = 0;
    let mut skipped = 0;

    // Track what was successfully pushed so we can register it in the remote DB.
    let mut pushed_media_hashes: Vec<String> = Vec::new();
    // (media hash, local sidecar filename, remote sidecar filename)
    let mut pushed_sidecar_updates: Vec<(String, String, String)> = Vec::new();
    let mut media_conflicts = 0usize;
    let mut conflict_paths: Vec<String> = Vec::new();

    // Push new media files
    for media in &new_media {
        if is_clash(media) {
            // A different file already occupies the media or a sidecar path on the remote.
            // Skip rather than silently overwrite it.
            media_conflicts += 1;
            conflict_paths.push(format!("{}/{}", media.relpath, media.filename));
            continue;
        }
        let local_path = lib.root().join(&media.relpath).join(&media.filename);
        if !push_file(&local_path, &remote, &media.relpath, &media.filename)? {
            continue;
        }
        files_pushed += 1;
        pushed_media_hashes.push(media.hash.clone());
        if let Ok(metadata) = std::fs::metadata(&local_path) {
            bytes_transferred += metadata.len();
        }

        // Also push any sidecars for this media
        if let Some(sidecars) = local_sidecars.get(&media.hash) {
            for sc_name in sidecars.keys() {
                let sc_path = lib.root().join(&media.relpath).join(sc_name);
                if sc_path.exists() {
                    let result = push_file(&sc_path, &remote, &media.relpath, sc_name)?;
                    if result {
                        sidecars_pushed += 1;
                        if let Ok(metadata) = std::fs::metadata(&sc_path) {
                            bytes_transferred += metadata.len();
                        }
                    }
                }
            }
        }
    }

    // Push sidecar updates
    for update in &sidecar_updates {
        if let Some(media) = local_media.get(update.hash) {
            let sc_path = lib.root().join(&media.relpath).join(&update.local.filename);
            if sc_path.exists() {
                let result = push_file(
                    &sc_path,
                    &remote,
                    update.remote_relpath,
                    &update.remote_filename,
                )?;
                if result {
                    sidecars_pushed += 1;
                    pushed_sidecar_updates.push((
                        update.hash.to_string(),
                        update.local.filename.clone(),
                        update.remote_filename.clone(),
                    ));
                    if let Ok(metadata) = std::fs::metadata(&sc_path) {
                        bytes_transferred += metadata.len();
                    }
                }
            }
        }
    }

    // Handle resolved conflicts
    for conflict in &conflicts {
        if let Some(resolution) = conflict_resolutions.get(&conflict_key(conflict)) {
            match resolution {
                ConflictResolution::UseLocal => {
                    let result = push_file(
                        &conflict.local_path,
                        &remote,
                        &conflict.remote_relpath,
                        &conflict.remote_sidecar_filename,
                    )?;
                    if result {
                        conflicts_resolved += 1;
                        pushed_sidecar_updates.push((
                            conflict.media_hash.clone(),
                            conflict.sidecar_filename.clone(),
                            conflict.remote_sidecar_filename.clone(),
                        ));
                        if let Ok(metadata) = std::fs::metadata(&conflict.local_path) {
                            bytes_transferred += metadata.len();
                        }
                    }
                }
                ConflictResolution::UseRemote => {
                    // Remote wins - nothing to push
                    skipped += 1;
                }
                ConflictResolution::Skip => {
                    skipped += 1;
                }
            }
        }
    }

    if media_conflicts > 0 {
        println!(
            "\n[!] Skipped {} new media: a different file already occupies the same remote path \
             (not overwritten):",
            media_conflicts
        );
        for p in conflict_paths.iter().take(10) {
            println!("  - {}", p);
        }
        if conflict_paths.len() > 10 {
            println!("  ... and {} more", conflict_paths.len() - 10);
        }
    }

    // Register pushed content in the remote DB so the remote library self-describes
    // without needing a separate scan. For SSH remotes the remote DB was copied to a
    // temp file, so push the updated copy back afterward.
    if !pushed_media_hashes.is_empty() || !pushed_sidecar_updates.is_empty() {
        let local_conn = lib.database().connection_ref();
        remote_conn.execute_batch("BEGIN")?;
        for hash in &pushed_media_hashes {
            register_media_row(local_conn, &remote_conn, hash)?;
        }
        for (media_hash, local_name, remote_name) in &pushed_sidecar_updates {
            upsert_sidecar_row(local_conn, &remote_conn, media_hash, local_name, remote_name)?;
        }
        remote_conn.execute_batch("COMMIT")?;

        if let Some(expected) = &remote_db_cksum {
            drop(remote_conn);
            upload_remote_db(&remote, &remote_db_path, expected)?;
        }
    }

    // Record push in history
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let now_str = now.format(DB_DATE_FORMAT).unwrap();

    let conn = lib.database_mut().connection();
    conn.execute(
        "INSERT INTO backup_history (target_path, started_at, completed_at, files_copied, bytes_copied, status)
         VALUES (?1, ?2, ?2, ?3, ?4, 'completed')",
        params![
            remote_str,
            now_str,
            (files_pushed + sidecars_pushed) as i64,
            bytes_transferred as i64
        ],
    )?;

    Ok(PushResult {
        files_pushed,
        sidecars_pushed,
        bytes_transferred,
        conflicts_resolved,
        skipped,
        media_conflicts,
    })
}

/// Order two stored `modified_at` timestamps by instant. Return `None` if either fails to parse.
fn compare_modified(a: &str, b: &str) -> Option<Ordering> {
    let a = OffsetDateTime::parse(a, DB_DATE_FORMAT).ok()?;
    let b = OffsetDateTime::parse(b, DB_DATE_FORMAT).ok()?;
    Some(a.cmp(&b))
}

/// List the remote-relative paths and local sources a new media and its sidecars would occupy.
fn new_media_targets(
    root: &Path,
    media: &MediaInfo,
    local_sidecars: &HashMap<String, HashMap<String, SidecarInfo>>,
) -> Vec<(String, PathBuf)> {
    let dir = root.join(&media.relpath);
    let mut targets = vec![(
        format!("{}/{}", media.relpath, media.filename),
        dir.join(&media.filename),
    )];
    if let Some(sidecars) = local_sidecars.get(&media.hash) {
        for name in sidecars.keys() {
            targets.push((format!("{}/{}", media.relpath, name), dir.join(name)));
        }
    }
    targets
}

/// Find remote-relative paths (lowercased) of new media targets already taken on the remote.
///
/// A path is taken if the remote DB tracks it or a file exists there. On a mounted remote an
/// existing untracked file with the same content as the local file does not count.
fn find_clashes(
    lib: &Library,
    remote: &RemoteLibrary,
    remote_paths: &HashSet<String>,
    new_media: &[&MediaInfo],
    local_sidecars: &HashMap<String, HashMap<String, SidecarInfo>>,
) -> Result<HashSet<String>> {
    let mut clashes = HashSet::new();
    let mut unchecked = Vec::new();
    for media in new_media {
        for (rel, local) in new_media_targets(lib.root(), media, local_sidecars) {
            let key = rel.to_lowercase();
            if remote_paths.contains(&key) {
                clashes.insert(key);
            } else {
                unchecked.push((rel, local));
            }
        }
    }

    if remote.is_ssh {
        for rel in remote_existing(remote, unchecked.iter().map(|(rel, _)| rel.as_str()))? {
            clashes.insert(rel.to_lowercase());
        }
    } else {
        let root = remote.local_path.as_ref().unwrap();
        for (rel, local) in unchecked {
            let dest = root.join(&rel);
            if dest.exists() && !same_file_contents(&dest, &local) {
                clashes.insert(rel.to_lowercase());
            }
        }
    }
    Ok(clashes)
}

/// Compare two files by hash. A read error counts as different.
fn same_file_contents(a: &Path, b: &Path) -> bool {
    match (hash_file(a), hash_file(b)) {
        (Ok(ha), Ok(hb)) => ha == hb,
        _ => false,
    }
}

/// Return which of the remote-relative paths exist on an SSH remote, in one round trip.
fn remote_existing<'a>(
    remote: &RemoteLibrary,
    rels: impl Iterator<Item = &'a str>,
) -> Result<Vec<String>> {
    let input: String = rels.map(|r| format!("{}\n", r)).collect();
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let script = format!(
        "cd {} && while IFS= read -r f; do [ -e \"$f\" ] && printf '%s\\n' \"$f\"; done; true",
        shell_quote(remote.get_ssh_path())
    );
    let mut child = Command::new("ssh")
        .arg(remote.get_ssh_host())
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(PhotosortError::Remote(
            "Failed to check remote paths for conflicts".to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// Run `cksum` on a local file and return its trimmed output.
fn local_cksum(path: &Path) -> Result<String> {
    let output = Command::new("cksum")
        .stdin(std::fs::File::open(path)?)
        .output()?;
    if !output.status.success() {
        return Err(PhotosortError::Remote("cksum failed".to_string()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Upload the updated remote DB to a temporary name, then swap it in with `mv`.
///
/// The swap happens only if the remote `library.db` still matches `expected` (its `cksum`
/// at download time) and has no pending WAL, so remote writes made meanwhile are not lost.
fn upload_remote_db(remote: &RemoteLibrary, db_path: &Path, expected: &str) -> Result<()> {
    let upload = format!("library.db.photosort-upload-{}", std::process::id());
    let dest = format!(
        "{}:{}/{}",
        remote.get_ssh_host(),
        remote.get_ssh_path(),
        upload
    );
    let status = Command::new("scp").arg(db_path).arg(&dest).status()?;
    if !status.success() {
        return Err(PhotosortError::Remote(
            "Files were pushed but the updated remote database could not be uploaded. \
             Run `photosort scan` on the remote to register them."
                .to_string(),
        ));
    }

    let script = format!(
        "cd {dir} && if [ \"$(cksum < library.db)\" = {expected} ] && [ ! -s library.db-wal ]; \
         then mv -f {upload} library.db; else rm -f {upload}; exit 3; fi",
        dir = shell_quote(remote.get_ssh_path()),
        expected = shell_quote(expected),
        upload = shell_quote(&upload),
    );
    let status = Command::new("ssh")
        .arg(remote.get_ssh_host())
        .arg(script)
        .status()?;
    match status.code() {
        Some(0) => Ok(()),
        Some(3) => Err(PhotosortError::Remote(
            "Files were pushed but the remote database changed during the push, so it was not \
             replaced. Run `photosort scan` on the remote to register the pushed files."
                .to_string(),
        )),
        _ => Err(PhotosortError::Remote(
            "Files were pushed but the remote database could not be replaced. \
             Run `photosort scan` on the remote to register them."
                .to_string(),
        )),
    }
}

/// Quote `s` as a single POSIX shell word.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Identify a conflict by the media it belongs to and the sidecar filename.
fn conflict_key(conflict: &SidecarConflict) -> (String, String) {
    (
        conflict.media_hash.clone(),
        conflict.sidecar_filename.clone(),
    )
}

/// Copy a media row (and all its sidecars) from the local DB into the remote DB.
fn register_media_row(local: &Connection, remote: &Connection, hash: &str) -> Result<()> {
    let row = local.query_row(
        "SELECT hash, filename, relpath, media_type, filetype, file_size, created_at, imported_at, \
         camera_make, camera_model, lens, focal_length, aperture, shutter_speed, iso, gps_lat, gps_lon \
         FROM media WHERE hash = ?1",
        params![hash],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, Option<String>>(12)?,
                r.get::<_, Option<String>>(13)?,
                r.get::<_, Option<i64>>(14)?,
                r.get::<_, Option<f64>>(15)?,
                r.get::<_, Option<f64>>(16)?,
            ))
        },
    )?;

    remote.execute(
        "INSERT OR IGNORE INTO media \
         (hash, filename, relpath, media_type, filetype, file_size, created_at, imported_at, \
          camera_make, camera_model, lens, focal_length, aperture, shutter_speed, iso, gps_lat, gps_lon) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
        params![
            row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10, row.11,
            row.12, row.13, row.14, row.15, row.16
        ],
    )?;

    copy_sidecars(local, remote, hash)
}

/// Copy all sidecar rows for a media (by hash) from the local DB into the remote DB.
fn copy_sidecars(local: &Connection, remote: &Connection, media_hash: &str) -> Result<()> {
    let remote_id: i64 = remote.query_row(
        "SELECT id FROM media WHERE hash = ?1",
        params![media_hash],
        |r| r.get(0),
    )?;
    let local_id: i64 =
        local.query_row("SELECT id FROM media WHERE hash = ?1", params![media_hash], |r| {
            r.get(0)
        })?;

    let mut stmt = local.prepare(
        "SELECT filename, filetype, file_size, hash, modified_at FROM sidecars WHERE media_id = ?1",
    )?;
    let rows = stmt.query_map(params![local_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    for row in rows {
        let (filename, filetype, file_size, sc_hash, modified_at) = row?;
        remote.execute(
            "INSERT OR REPLACE INTO sidecars (media_id, filename, filetype, file_size, hash, modified_at) \
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![remote_id, filename, filetype, file_size, sc_hash, modified_at],
        )?;
    }
    Ok(())
}

/// Upsert a single sidecar row for an already-present remote media (sidecar updates, conflicts).
fn upsert_sidecar_row(
    local: &Connection,
    remote: &Connection,
    media_hash: &str,
    sidecar_filename: &str,
    remote_filename: &str,
) -> Result<()> {
    let remote_id: i64 = match remote.query_row(
        "SELECT id FROM media WHERE hash = ?1",
        params![media_hash],
        |r| r.get(0),
    ) {
        Ok(id) => id,
        Err(_) => return Ok(()),
    };
    let local_id: i64 =
        local.query_row("SELECT id FROM media WHERE hash = ?1", params![media_hash], |r| {
            r.get(0)
        })?;

    let sc = local.query_row(
        "SELECT filename, filetype, file_size, hash, modified_at FROM sidecars \
         WHERE media_id = ?1 AND filename = ?2",
        params![local_id, sidecar_filename],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        },
    );

    if let Ok((_, filetype, file_size, sc_hash, modified_at)) = sc {
        remote.execute(
            "INSERT OR REPLACE INTO sidecars (media_id, filename, filetype, file_size, hash, modified_at) \
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![remote_id, remote_filename, filetype, file_size, sc_hash, modified_at],
        )?;
    }
    Ok(())
}

/// Get the lowercased "relpath/filename" of every media and sidecar tracked in a database.
/// Lowercased because remote file systems are often case-insensitive.
fn get_path_set(conn: &Connection) -> Result<HashSet<String>> {
    let mut set = HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT relpath, filename FROM media
         UNION ALL
         SELECT m.relpath, s.filename FROM sidecars s JOIN media m ON s.media_id = m.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(format!(
            "{}/{}",
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?
        )
        .to_lowercase())
    })?;
    for row in rows {
        set.insert(row?);
    }
    Ok(set)
}

/// Get a map of hash -> MediaInfo from a database connection.
fn get_media_map(conn: &rusqlite::Connection) -> Result<HashMap<String, MediaInfo>> {
    let mut map = HashMap::new();
    let mut stmt = conn.prepare("SELECT hash, filename, relpath FROM media")?;

    let rows = stmt.query_map([], |row| {
        Ok(MediaInfo {
            hash: row.get(0)?,
            filename: row.get(1)?,
            relpath: row.get(2)?,
        })
    })?;

    for row in rows {
        let info = row?;
        map.insert(info.hash.clone(), info);
    }

    Ok(map)
}

/// Get a map of media_hash -> (sidecar_filename -> SidecarInfo) from a database connection.
fn get_sidecar_map(
    conn: &rusqlite::Connection,
) -> Result<HashMap<String, HashMap<String, SidecarInfo>>> {
    let mut map: HashMap<String, HashMap<String, SidecarInfo>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT m.hash, s.filename, s.modified_at, s.file_size
         FROM sidecars s
         JOIN media m ON s.media_id = m.id",
    )?;

    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;

    for row in rows {
        let (hash, filename, modified_at, file_size) = row?;
        map.entry(hash).or_default().insert(
            filename.clone(),
            SidecarInfo {
                filename,
                modified_at,
                file_size,
            },
        );
    }

    Ok(map)
}

/// Push a single file to `relpath/name` on the remote.
fn push_file(local_path: &Path, remote: &RemoteLibrary, relpath: &str, name: &str) -> Result<bool> {
    if !local_path.exists() {
        return Ok(false);
    }

    if remote.is_ssh {
        // Use rsync for SSH
        let ssh_host = remote.get_ssh_host();
        let ssh_path = remote.get_ssh_path();
        let remote_file = format!("{}:{}/{}/{}", ssh_host, ssh_path, relpath, name);

        // Ensure remote directory exists
        Command::new("ssh")
            .arg(ssh_host)
            .arg(format!("mkdir -p {}", shell_quote(&format!("{}/{}", ssh_path, relpath))))
            .status()?;

        let status = Command::new("rsync")
            .arg("-av")
            .arg(local_path)
            .arg(&remote_file)
            .status()?;

        Ok(status.success())
    } else {
        // Direct file copy for mounted paths
        let remote_path = remote.local_path.as_ref().unwrap().join(relpath);
        std::fs::create_dir_all(&remote_path)?;

        copy_atomic(local_path, &remote_path.join(name))?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_local_path() {
        // This test just validates the parsing logic
        let result = RemoteLibrary::parse("/some/nonexistent/path");
        assert!(result.is_err()); // Should fail because path doesn't exist
    }

    #[test]
    fn test_compare_modified_uses_instants() {
        // 12:00 UTC is earlier than 08:00 at UTC-7 (15:00 UTC)
        assert_eq!(
            compare_modified("2024:01:01 12:00:00.0+00:00", "2024:01:01 08:00:00.0-07:00"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_modified("2024:01:01 15:00:00.0+00:00", "2024:01:01 08:00:00.0-07:00"),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_modified("garbage", "2024:01:01 08:00:00.0-07:00"), None);
    }

    #[test]
    fn test_shell_quote() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn test_parse_ssh_path() {
        let result = RemoteLibrary::parse("user@host:/path/to/library").unwrap();
        assert!(result.is_ssh);
        assert_eq!(result.path, "user@host:/path/to/library");
    }
}
