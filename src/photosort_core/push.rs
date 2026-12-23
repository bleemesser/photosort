use crate::photosort_core::error::{PhotosortError, Result};
use crate::photosort_core::import::{copy_verified, hash_file, hash_matches, lock_library, Library, DB_DATE_FORMAT, LOCK_FILE};
use crate::photosort_core::prompt::ask;
use crate::photosort_core::sidecar::rename_sidecar_for_media;
use base64::{engine::general_purpose, Engine};
use rusqlite::{params, Connection};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::Write;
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
    /// Files that could not be read, copied, or verified.
    pub failures: usize,
}

/// A sidecar as it is on the local disk, which can be newer than its database row.
#[derive(Debug, Clone)]
struct LocalSidecar {
    path: PathBuf,
    filename: String,
    hash: String,
    file_size: i64,
    modified_at: String,
}

/// A local sidecar to place next to a media that the remote already has.
#[derive(Debug)]
struct SidecarPush {
    media_hash: String,
    media_filename: String,
    local: LocalSidecar,
    /// Remote media folder, which can differ from the local one.
    remote_relpath: String,
    /// Sidecar filename on the remote, derived from the remote media filename.
    remote_filename: String,
    /// Remote database row for this sidecar.
    remote_row: Option<SidecarInfo>,
}

impl SidecarPush {
    fn remote_path(&self) -> String {
        format!("{}/{}", self.remote_relpath, self.remote_filename)
    }
}

/// A media that the remote does not have, with its sidecars.
struct NewMedia<'a> {
    info: &'a MediaInfo,
    sidecars: Vec<LocalSidecar>,
}

/// A sidecar row to write to the remote database.
struct SidecarRow {
    media_hash: String,
    filename: String,
    remote_path: String,
    sidecar: LocalSidecar,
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
        self.path.split_once(':').map_or("", |(host, _)| host)
    }

    /// Get SSH path from path (e.g., "/path" from "user@host:/path")
    fn get_ssh_path(&self) -> &str {
        self.path.split_once(':').map_or("", |(_, path)| path)
    }

    /// Get the database for comparison.
    /// For SSH remotes, this copies the DB locally first.
    pub fn get_database_path(&self) -> Result<PathBuf> {
        if self.is_ssh {
            // only the main file is downloaded and replaced, so rows still in the WAL would be lost
            let status = Command::new("ssh")
                .arg(self.get_ssh_host())
                .arg(format!(
                    "test ! -s {}",
                    shell_quote(&format!("{}/library.db-wal", self.get_ssh_path()))
                ))
                .status()?;
            if !status.success() {
                return Err(PhotosortError::Remote(
                    "The remote database is in use or was not closed cleanly. If no photosort is \
                     running there, run `photosort info` on the remote library, then push again."
                        .to_string(),
                ));
            }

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
#[derive(Debug, Clone)]
struct SidecarInfo {
    filename: String,
    hash: String,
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

    if let Some(path) = &remote.local_path
        && path.canonicalize()? == lib.root().canonicalize()?
    {
        return Err(PhotosortError::Library(
            "the remote is the local library itself".to_string(),
        ));
    }
    let _locks = if dry_run {
        Vec::new()
    } else {
        std::iter::once(lib.root())
            .chain(remote.local_path.as_deref())
            .map(lock_library)
            .collect::<Result<Vec<_>>>()?
    };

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
    let remote_paths = get_path_hashes(&remote_conn)?;

    let mut failures: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();

    // Categorize files, in a stable order
    let mut sorted_media: Vec<&MediaInfo> = local_media.values().collect();
    sorted_media.sort_by(|a, b| (&a.relpath, &a.filename).cmp(&(&b.relpath, &b.filename)));

    let mut new_media: Vec<NewMedia> = Vec::new();
    let mut candidates: Vec<SidecarPush> = Vec::new();
    for info in sorted_media {
        if remote.is_ssh && info.filename.contains('\n') {
            failures.push(format!("{:?}: names with line breaks cannot be pushed over SSH", info.filename));
            continue;
        }
        let dir = lib.root().join(&info.relpath);
        let remote_info = remote_media.get(&info.hash);
        if remote_info.is_none() && !dir.join(&info.filename).exists() {
            missing.push(format!("{}/{}", info.relpath, info.filename));
            continue;
        }

        let mut sidecars = Vec::new();
        for row in local_sidecars.get(&info.hash).into_iter().flat_map(|m| m.values()) {
            let path = dir.join(&row.filename);
            if !path.exists() {
                missing.push(format!("{}/{}", info.relpath, row.filename));
                continue;
            }
            match read_local_sidecar(path, row) {
                Ok(sidecar) => sidecars.push(sidecar),
                Err(e) => failures.push(format!("{}/{}: {}", info.relpath, row.filename, e)),
            }
        }

        let Some(remote_info) = remote_info else {
            new_media.push(NewMedia { info, sidecars });
            continue;
        };
        // The remote copy can live under a different folder or name, so sidecars are placed
        // relative to the remote media.
        for local in sidecars {
            let name = rename_sidecar_for_media(&local.filename, &remote_info.filename)
                .unwrap_or_else(|| local.filename.clone());
            let remote_row = remote_sidecars.get(&info.hash).and_then(|rows| {
                rows.get(&name)
                    .or_else(|| rows.values().find(|r| r.filename.eq_ignore_ascii_case(&name)))
            });
            if remote_row.is_some_and(|r| r.hash == local.hash) {
                continue; // in sync
            }
            candidates.push(SidecarPush {
                media_hash: info.hash.clone(),
                media_filename: info.filename.clone(),
                local,
                remote_relpath: remote_info.relpath.clone(),
                remote_filename: remote_row.map_or(name, |r| r.filename.clone()),
                remote_row: remote_row.cloned(),
            });
        }
    }

    // Hash whatever occupies the destination paths. The remote database alone is not enough,
    // since remote files can be untracked or edited since the last scan.
    let mut destinations: Vec<String> = candidates.iter().map(|c| c.remote_path()).collect();
    for media in &new_media {
        let path = format!("{}/{}", media.info.relpath, media.info.filename);
        if !remote_paths.contains_key(&path.to_lowercase()) {
            destinations.push(path);
        }
        let dir = &media.info.relpath;
        destinations.extend(media.sidecars.iter().map(|s| format!("{}/{}", dir, s.filename)));
    }
    let existing = remote_hashes(&remote, &destinations)?;

    let mut sidecar_updates: Vec<SidecarPush> = Vec::new();
    let mut conflicts: Vec<SidecarPush> = Vec::new();
    let mut sidecar_rows: Vec<SidecarRow> = Vec::new();
    let mut planned: HashMap<String, String> = HashMap::new();
    for candidate in candidates {
        let path = candidate.remote_path();
        let planned_hash = planned
            .entry(path.to_lowercase())
            .or_insert_with(|| candidate.local.hash.clone());
        if *planned_hash != candidate.local.hash {
            failures.push(format!(
                "{}: another local sidecar with different edits maps to the same remote path {}",
                candidate.local.path.display(),
                path
            ));
            continue;
        }
        match existing.get(&path) {
            None => sidecar_updates.push(candidate),
            // the file is already there and only its row is missing or stale
            Some(Some(hash)) if *hash == candidate.local.hash => {
                sidecar_rows.push(candidate.into_row());
            }
            Some(hash) => {
                let safe_to_replace = candidate.remote_row.as_ref().is_some_and(|row| {
                    hash.as_ref() == Some(&row.hash)
                        && compare_modified(&candidate.local.modified_at, &row.modified_at)
                            == Some(Ordering::Greater)
                });
                if safe_to_replace {
                    sidecar_updates.push(candidate);
                } else {
                    conflicts.push(candidate);
                }
            }
        }
    }

    // New media are placed at their local relpath/filename. Skip any whose media or sidecar
    // path is already taken on the remote by a different file.
    let (clashing, new_media): (Vec<_>, Vec<_>) = new_media
        .into_iter()
        .partition(|m| is_clash(m, &remote_paths, &existing));

    // Report what we found
    println!("\n---------------------------------");
    println!("Push Summary:");
    println!("  New media:        {}", new_media.len());
    println!("  Sidecar updates:  {}", sidecar_updates.len());
    println!("  Conflicts:        {}", conflicts.len());
    println!("---------------------------------\n");

    print_paths(
        "[!] Recorded in the local library but missing on disk, not pushed (run `photosort scan`):",
        &missing,
    );
    let clashing: Vec<String> = clashing
        .iter()
        .map(|m| format!("{}/{}", m.info.relpath, m.info.filename))
        .collect();
    print_paths(
        &format!(
            "[!] {} {} new media: a different file already occupies the same remote path (not overwritten):",
            if dry_run { "Would skip" } else { "Skipping" },
            clashing.len()
        ),
        &clashing,
    );

    let mut result = PushResult {
        files_pushed: 0,
        sidecars_pushed: 0,
        bytes_transferred: 0,
        conflicts_resolved: 0,
        skipped: 0,
        media_conflicts: clashing.len(),
        failures: failures.len(),
    };

    if dry_run {
        let paths: Vec<String> = new_media
            .iter()
            .map(|m| format!("{}/{}", m.info.relpath, m.info.filename))
            .collect();
        print_paths(&format!("Would push {} new media files:", paths.len()), &paths);
        let paths: Vec<String> = sidecar_updates.iter().map(|u| u.remote_path()).collect();
        print_paths(&format!("Would update {} sidecars:", paths.len()), &paths);
        let paths: Vec<String> = conflicts.iter().map(|c| c.remote_path()).collect();
        print_paths(&format!("{} conflicts would need resolution:", paths.len()), &paths);
        print_paths("[!] Failed:", &failures);
        return Ok(result);
    }

    if new_media.is_empty()
        && sidecar_updates.is_empty()
        && conflicts.is_empty()
        && sidecar_rows.is_empty()
    {
        if clashing.is_empty() && missing.is_empty() && failures.is_empty() {
            println!("Everything is in sync. Nothing to push.");
        }
        print_paths("[!] Failed:", &failures);
        return Ok(result);
    }

    let resolutions = resolve_conflicts(&conflicts)?;

    // Push new media files
    let mut pushed_media: Vec<&str> = Vec::new();
    for NewMedia { info, sidecars } in &new_media {
        let local_path = lib.root().join(&info.relpath).join(&info.filename);
        match push_file(&local_path, &info.hash, &remote, &info.relpath, &info.filename, false) {
            Ok(bytes) => result.bytes_transferred += bytes,
            Err(e) => {
                failures.push(format!("{}/{}: {}", info.relpath, info.filename, e));
                continue;
            }
        }
        result.files_pushed += 1;
        pushed_media.push(&info.hash);

        for sc in sidecars {
            match push_file(&sc.path, &sc.hash, &remote, &info.relpath, &sc.filename, false) {
                Ok(bytes) => {
                    result.bytes_transferred += bytes;
                    result.sidecars_pushed += 1;
                    sidecar_rows.push(SidecarRow {
                        media_hash: info.hash.clone(),
                        filename: sc.filename.clone(),
                        remote_path: format!("{}/{}", info.relpath, sc.filename),
                        sidecar: sc.clone(),
                    });
                }
                Err(e) => failures.push(format!("{}/{}: {}", info.relpath, sc.filename, e)),
            }
        }
    }

    // Push sidecar updates and conflicts resolved in favor of the local file
    let updates = sidecar_updates.into_iter().map(|u| (u, false));
    let resolved = conflicts.into_iter().zip(&resolutions).filter_map(|(c, resolution)| {
        if *resolution == ConflictResolution::UseLocal {
            return Some((c, true));
        }
        result.skipped += 1;
        None
    });
    for (update, was_conflict) in updates.chain(resolved.collect::<Vec<_>>()) {
        let replace = was_conflict || update.remote_row.is_some();
        match push_file(
            &update.local.path,
            &update.local.hash,
            &remote,
            &update.remote_relpath,
            &update.remote_filename,
            replace,
        ) {
            Ok(bytes) => {
                result.bytes_transferred += bytes;
                if was_conflict {
                    result.conflicts_resolved += 1;
                } else {
                    result.sidecars_pushed += 1;
                }
                sidecar_rows.push(update.into_row());
            }
            Err(e) => failures.push(format!("{}: {}", update.remote_path(), e)),
        }
    }

    if remote.is_ssh {
        let mut expected: HashMap<String, String> = HashMap::new();
        for hash in &pushed_media {
            let info = &local_media[*hash];
            expected.insert(format!("{}/{}", info.relpath, info.filename), hash.to_string());
        }
        for row in &sidecar_rows {
            expected.insert(row.remote_path.clone(), row.sidecar.hash.clone());
        }
        println!("Verifying {} file(s) on the remote...", expected.len());
        let paths: Vec<String> = expected.keys().cloned().collect();
        let actual = remote_hashes(&remote, &paths)?;
        expected.retain(|path, hash| {
            !matches!(actual.get(path), Some(Some(h)) if hash_matches(hash, h))
        });
        for path in expected.keys() {
            failures.push(format!("{}: the remote file does not match what was sent", path));
        }
        pushed_media.retain(|hash| {
            let info = &local_media[*hash];
            !expected.contains_key(&format!("{}/{}", info.relpath, info.filename))
        });
        sidecar_rows.retain(|row| !expected.contains_key(&row.remote_path));
    }

    print_paths("[!] Failed:", &failures);
    result.failures = failures.len();

    // Register pushed content in the remote DB so the remote library self-describes
    // without needing a separate scan. For SSH remotes the remote DB was copied to a
    // temp file, so push the updated copy back afterward.
    if !pushed_media.is_empty() || !sidecar_rows.is_empty() {
        let local_conn = lib.database().connection_ref();
        let tx = remote_conn.unchecked_transaction()?;
        for hash in &pushed_media {
            register_media_row(local_conn, &tx, hash)?;
        }
        for row in &sidecar_rows {
            upsert_sidecar_row(&tx, row)?;
        }
        tx.commit()?;

        if let Some(expected) = &remote_db_cksum {
            remote_conn.close().map_err(|(_, e)| e)?;
            upload_remote_db(&remote, &remote_db_path, expected)?;
        }
    }

    // Record push in history
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let now_str = now.format(DB_DATE_FORMAT).unwrap();

    let conn = lib.database_mut().connection();
    conn.execute(
        "INSERT INTO backup_history (target_path, started_at, completed_at, files_copied, bytes_copied, status)
         VALUES (?1, ?2, ?2, ?3, ?4, ?5)",
        params![
            remote_str,
            now_str,
            (result.files_pushed + result.sidecars_pushed) as i64,
            result.bytes_transferred as i64,
            if result.failures == 0 { "completed" } else { "failed" }
        ],
    )?;

    Ok(result)
}

impl SidecarPush {
    fn into_row(self) -> SidecarRow {
        SidecarRow {
            remote_path: self.remote_path(),
            media_hash: self.media_hash,
            filename: self.remote_filename,
            sidecar: self.local,
        }
    }
}

/// Print a heading and up to 10 paths. Print nothing if there are none.
fn print_paths(heading: &str, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    println!("{}", heading);
    for path in paths.iter().take(10) {
        println!("  - {}", path);
    }
    if paths.len() > 10 {
        println!("  ... and {} more", paths.len() - 10);
    }
    println!();
}

/// Ask how to resolve each conflict, once per remote path. Skip the rest at end of input.
fn resolve_conflicts(conflicts: &[SidecarPush]) -> Result<Vec<ConflictResolution>> {
    let mut by_path: HashMap<String, ConflictResolution> = HashMap::new();
    let mut for_all = None;
    let mut resolutions = Vec::new();
    for conflict in conflicts {
        let path = conflict.remote_path().to_lowercase();
        if let Some(resolution) = for_all.or_else(|| by_path.get(&path).copied()) {
            resolutions.push(resolution);
            continue;
        }

        println!("Conflict for {} ({}):", conflict.media_filename, conflict.local.filename);
        println!(
            "  Local:  modified {} ({} bytes)",
            conflict.local.modified_at, conflict.local.file_size
        );
        match &conflict.remote_row {
            Some(row) => println!(
                "  Remote: modified {} ({} bytes) when last scanned",
                row.modified_at, row.file_size
            ),
            None => println!("  Remote: {} exists but is not in the remote database", path),
        }
        println!("\n  [L]ocal wins  [R]emote wins  [S]kip  [A]ll-local  [N]one (skip all)");
        let answer = ask("  Choice: ")?;
        let resolution = match answer.as_deref().map(str::to_uppercase).as_deref() {
            Some("L") => ConflictResolution::UseLocal,
            Some("R") => ConflictResolution::UseRemote,
            Some("A") => *for_all.insert(ConflictResolution::UseLocal),
            Some("N") | None => *for_all.insert(ConflictResolution::Skip),
            _ => ConflictResolution::Skip,
        };
        println!();
        by_path.insert(path, resolution);
        resolutions.push(resolution);
    }
    Ok(resolutions)
}

/// Read a sidecar from disk. Take the recorded modification time if the content is unchanged,
/// since that is the time of the edit rather than of the import.
fn read_local_sidecar(path: PathBuf, row: &SidecarInfo) -> Result<LocalSidecar> {
    let metadata = std::fs::metadata(&path)?;
    let hash = hash_file(&path)?;
    let modified_at = if hash == row.hash {
        row.modified_at.clone()
    } else {
        OffsetDateTime::from(metadata.modified()?).format(DB_DATE_FORMAT).unwrap()
    };
    Ok(LocalSidecar {
        path,
        filename: row.filename.clone(),
        hash,
        file_size: metadata.len() as i64,
        modified_at,
    })
}

/// Order two stored `modified_at` timestamps by instant. Return `None` if either fails to parse.
fn compare_modified(a: &str, b: &str) -> Option<Ordering> {
    let a = OffsetDateTime::parse(a, DB_DATE_FORMAT).ok()?;
    let b = OffsetDateTime::parse(b, DB_DATE_FORMAT).ok()?;
    Some(a.cmp(&b))
}

/// Check whether a new media or one of its sidecars would land on a different remote file.
///
/// `tracked` holds the recorded hash of every path in the remote database, and `existing` the
/// actual hash of destinations that exist. A sidecar can share its path with that of another
/// media (RAW and JPG of one shot) as long as the content is the same.
fn is_clash(
    media: &NewMedia,
    tracked: &HashMap<String, String>,
    existing: &HashMap<String, Option<String>>,
) -> bool {
    let path = format!("{}/{}", media.info.relpath, media.info.filename);
    if tracked.contains_key(&path.to_lowercase()) {
        return true;
    }
    let same_media = |hash: &Option<String>| {
        hash.as_ref().is_some_and(|h| hash_matches(&media.info.hash, h))
    };
    if existing.get(&path).is_some_and(|hash| !same_media(hash)) {
        return true;
    }
    media.sidecars.iter().any(|sc| {
        let path = format!("{}/{}", media.info.relpath, sc.filename);
        match existing.get(&path) {
            Some(hash) => hash.as_ref() != Some(&sc.hash),
            None => tracked.get(&path.to_lowercase()).is_some_and(|h| *h != sc.hash),
        }
    })
}

/// Hash the files that exist at the given library-relative paths on the remote. Paths where
/// nothing exists are left out, and a path that cannot be read maps to `None`.
fn remote_hashes(
    remote: &RemoteLibrary,
    paths: &[String],
) -> Result<HashMap<String, Option<String>>> {
    if let Some(root) = &remote.local_path {
        return Ok(paths
            .iter()
            .filter(|p| std::fs::symlink_metadata(root.join(p)).is_ok())
            .map(|p| (p.clone(), hash_file(&root.join(p)).ok()))
            .collect());
    }
    if paths.is_empty() {
        return Ok(HashMap::new());
    }

    // one round trip: paths go in on stdin, "<sha256> <path>" lines come out. macOS has no
    // sha256sum
    let script = format!(
        "cd {} || exit 1; \
         if command -v sha256sum >/dev/null 2>&1; then h() {{ sha256sum; }}; \
         elif command -v shasum >/dev/null 2>&1; then h() {{ shasum -a 256; }}; \
         else echo 'photosort: the remote needs sha256sum or shasum' >&2; exit 1; fi; \
         while IFS= read -r f; do if [ -e \"$f\" ] || [ -L \"$f\" ]; then \
         printf '%s %s\\n' \"$(h < \"$f\" 2>/dev/null | cut -d' ' -f1)\" \"$f\"; fi; done",
        shell_quote(remote.get_ssh_path())
    );
    let input: String = paths.iter().map(|p| format!("{}\n", p)).collect();
    let mut child = Command::new("ssh")
        .arg(remote.get_ssh_host())
        .arg(format!("sh -c {}", shell_quote(&script)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    // write from another thread, since the remote blocks once its unread output fills the pipe
    let (written, output) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input.as_bytes()));
        let output = child.wait_with_output();
        (writer.join().unwrap(), output)
    });
    let output = output?;
    if !output.status.success() || written.is_err() {
        return Err(PhotosortError::Remote(
            "Failed to check remote paths for conflicts".to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(hex, path)| (path.to_string(), hex_to_base64(hex)))
        .collect())
}

/// Convert a hex SHA-256 to the base64 form stored in the database.
fn hex_to_base64(hex: &str) -> Option<String> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..64)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect();
    Some(general_purpose::STANDARD.encode(bytes?))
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

    // hold the library lock for the swap where the remote has flock (macOS does not)
    let script = format!(
        "cd {dir} && exec 9>>{lock} && \
         if command -v flock >/dev/null 2>&1 && ! flock -n 9; then rm -f {upload}; exit 3; fi; \
         if [ \"$(cksum < library.db)\" = {expected} ] && [ ! -s library.db-wal ]; \
         then mv -f {upload} library.db; else rm -f {upload}; exit 3; fi",
        dir = shell_quote(remote.get_ssh_path()),
        lock = shell_quote(LOCK_FILE),
        expected = shell_quote(expected),
        upload = shell_quote(&upload),
    );
    let status = Command::new("ssh")
        .arg(remote.get_ssh_host())
        .arg(format!("sh -c {}", shell_quote(&script)))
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

/// Copy a media row, without its sidecars, from the local DB into the remote DB.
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

    Ok(())
}

/// Write the row for a sidecar that was copied next to a media the remote database has.
fn upsert_sidecar_row(remote: &Connection, row: &SidecarRow) -> Result<()> {
    let filetype = Path::new(&row.filename)
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_uppercase();
    remote.execute(
        "INSERT OR REPLACE INTO sidecars (media_id, filename, filetype, file_size, hash, modified_at) \
         SELECT id, ?2, ?3, ?4, ?5, ?6 FROM media WHERE hash = ?1",
        params![
            row.media_hash,
            row.filename,
            filetype,
            row.sidecar.file_size,
            row.sidecar.hash,
            row.sidecar.modified_at
        ],
    )?;
    Ok(())
}

/// Get the lowercased "relpath/filename" and hash of every media and sidecar in a database.
/// Lowercased because remote file systems are often case-insensitive.
fn get_path_hashes(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare(
        "SELECT relpath, filename, hash FROM media
         UNION ALL
         SELECT m.relpath, s.filename, s.hash FROM sidecars s JOIN media m ON s.media_id = m.id",
    )?;
    let rows = stmt.query_map([], |r| {
        let path = format!("{}/{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?);
        Ok((path.to_lowercase(), r.get(2)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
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
        "SELECT m.hash, s.filename, s.modified_at, s.file_size, s.hash
         FROM sidecars s
         JOIN media m ON s.media_id = m.id",
    )?;

    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;

    for row in rows {
        let (hash, filename, modified_at, file_size, sidecar_hash) = row?;
        map.entry(hash).or_default().insert(
            filename.clone(),
            SidecarInfo {
                filename,
                hash: sidecar_hash,
                modified_at,
                file_size,
            },
        );
    }

    Ok(map)
}

/// Push a single file whose content hash is `hash` to `relpath/name` on the remote. Return the
/// number of bytes in the file, or 0 if the remote already has it.
fn push_file(
    local_path: &Path,
    hash: &str,
    remote: &RemoteLibrary,
    relpath: &str,
    name: &str,
    replace: bool,
) -> Result<u64> {
    if let Some(root) = &remote.local_path {
        // Direct file copy for mounted paths
        let dir = root.join(relpath);
        std::fs::create_dir_all(&dir)?;
        let dest = dir.join(name);
        if hash_file(&dest).is_ok_and(|h| hash_matches(hash, &h)) {
            return Ok(0);
        }
        return copy_verified(local_path, &dest, hash, replace).map_err(|e| {
            if e.kind() == std::io::ErrorKind::InvalidData {
                drifted()
            } else {
                e.into()
            }
        });
    }

    if !hash_matches(hash, &hash_file(local_path)?) {
        return Err(drifted());
    }

    // Use rsync for SSH
    let ssh_host = remote.get_ssh_host();
    let ssh_path = remote.get_ssh_path();
    let remote_file = format!("{}:{}/{}/{}", ssh_host, ssh_path, relpath, name);

    // Ensure remote directory exists
    let status = Command::new("ssh")
        .arg(ssh_host)
        .arg(format!("mkdir -p {}", shell_quote(&format!("{}/{}", ssh_path, relpath))))
        .status()?;
    if !status.success() {
        return Err(PhotosortError::Remote("could not create the remote folder".to_string()));
    }

    // -I: size and time can match while the content differs
    let mut rsync = Command::new("rsync");
    rsync.arg("-avI");
    if !replace {
        // a file that appeared since the check is kept, and fails the verification after the push
        rsync.arg("--ignore-existing");
    }
    let status = rsync
        .arg(local_path)
        .arg(&remote_file)
        .status()?;
    if !status.success() {
        return Err(PhotosortError::Rsync(format!("transfer failed ({})", status)));
    }
    Ok(std::fs::metadata(local_path)?.len())
}

fn drifted() -> PhotosortError {
    PhotosortError::Library(
        "content differs from the library record, not pushed. If you edited the file, run \
         `photosort scan --verify-media`. Otherwise it is damaged, restore it from a backup"
            .to_string(),
    )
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
    fn test_hex_to_base64() {
        let hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let base64 = "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
        assert_eq!(hex_to_base64(hex).as_deref(), Some(base64));
        assert_eq!(hex_to_base64(""), None);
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
