use crate::photosort_core::error::{PhotosortError, Result};
use crate::photosort_core::import::{lock_library, Library, DB_DATE_FORMAT, LOCK_FILE};
use crate::photosort_core::prompt::confirm;
use rusqlite::{params, Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::process::Command;
use time::OffsetDateTime;

/// Name of the database copy in the target until the media files are in place.
const DB_SNAPSHOT: &str = ".library.db.photosort-partial";

/// Result of a backup operation.
#[derive(Debug)]
pub struct BackupResult {
    pub files_copied: usize,
    pub bytes_transferred: u64,
    pub backup_id: i64,
}

/// Check if rsync is available on the system.
pub fn rsync_available() -> bool {
    Command::new("rsync")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Run a backup from a library to a target directory.
pub fn backup(lib: &mut Library, target_dir: &Path, dry_run: bool) -> Result<BackupResult> {
    if !rsync_available() {
        return Err(PhotosortError::Rsync(
            "rsync is not installed or not in PATH".to_string(),
        ));
    }

    if is_remote_spec(target_dir) {
        return Err(PhotosortError::Rsync(format!(
            "backup target {} looks like a remote path, but backup only supports local directories",
            target_dir.display()
        )));
    }

    // absolute paths, so rsync cannot read a colon as a remote host or a leading dash as a flag
    let source = resolve_path(lib.root());
    let target_dir = &resolve_path(target_dir);

    validate_backup_target(&source, target_dir)?;
    let _lock = if dry_run { None } else { Some(lock_library(&source)?) };
    if !dry_run && !confirm_foreign_target(lib, target_dir)? {
        return Err(PhotosortError::Cancelled);
    }

    if !dry_run && !target_dir.exists() {
        std::fs::create_dir_all(target_dir)?;
        println!("Created backup directory: {}", target_dir.display());
    }

    // Record backup start in database
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let now_str = now.format(DB_DATE_FORMAT).unwrap();

    let backup_id = if !dry_run {
        let conn = lib.database_mut().connection();
        conn.execute(
            "INSERT INTO backup_history (target_path, started_at, status) VALUES (?1, ?2, 'running')",
            params![target_dir.to_string_lossy().to_string(), now_str],
        )?;
        conn.last_insert_rowid()
    } else {
        0
    };

    // Build rsync command
    // -a: archive mode (preserves permissions, times, etc.)
    // -v: verbose
    // --delete-after: delete files in target that don't exist in source, once all transfers
    //   have succeeded, so an interrupted run does not remove anything
    // --progress: show progress
    // --stats: show transfer stats
    let mut cmd = Command::new("rsync");
    cmd.arg("-av")
        .arg("--delete-after")
        .arg("--progress")
        .arg("--stats");
    // the database is copied through SQLite instead, since copying a live file can corrupt it
    for name in ["library.db", "library.db-wal", "library.db-shm", "library.db-journal", DB_SNAPSHOT, LOCK_FILE] {
        cmd.arg(format!("--exclude=/{}", name));
    }

    if dry_run {
        cmd.arg("--dry-run");
    }

    // Ensure source path ends with / to copy contents, not the directory itself
    cmd.arg(source.join("")).arg(target_dir);

    println!(
        "{}Backing up {} -> {}",
        if dry_run { "[DRY RUN] " } else { "" },
        source.display(),
        target_dir.display()
    );

    let output = match run_backup(lib, cmd, target_dir, dry_run) {
        Ok(output) => output,
        Err(e) => {
            if !dry_run {
                let _ = std::fs::remove_file(target_dir.join(DB_SNAPSHOT));
                lib.database_mut().connection().execute(
                    "UPDATE backup_history SET status = 'failed' WHERE id = ?1",
                    params![backup_id],
                )?;
            }
            return Err(e);
        }
    };

    // Parse rsync stats output
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (files_copied, bytes_transferred) = parse_rsync_stats(&stdout);

    println!("\n{}", stdout);

    if !dry_run {
        // Update backup history
        let completed_at = OffsetDateTime::now_local()
            .unwrap_or_else(|_| OffsetDateTime::now_utc())
            .format(DB_DATE_FORMAT)
            .unwrap();

        let conn = lib.database_mut().connection();
        conn.execute(
            "UPDATE backup_history SET completed_at = ?1, files_copied = ?2, bytes_copied = ?3, status = 'completed' WHERE id = ?4",
            params![completed_at, files_copied as i64, bytes_transferred as i64, backup_id],
        )?;

        // Update backup state for all media
        conn.execute(
            "INSERT OR REPLACE INTO backup_state (media_id, last_backup_id, backed_up_at)
             SELECT id, ?1, ?2 FROM media",
            params![backup_id, completed_at],
        )?;
    }

    Ok(BackupResult {
        files_copied,
        bytes_transferred,
        backup_id,
    })
}

/// Snapshot the database, mirror the files with `rsync`, then put the snapshot in place.
fn run_backup(
    lib: &Library,
    mut rsync: Command,
    target: &Path,
    dry_run: bool,
) -> Result<std::process::Output> {
    let snapshot = target.join(DB_SNAPSHOT);
    if !dry_run {
        remove_if_exists(&snapshot)?;
        lib.database()
            .connection_ref()
            .execute("VACUUM INTO ?1", params![snapshot.to_string_lossy()])?;
    }

    let output = rsync.output()?;
    if !output.status.success() {
        return Err(PhotosortError::Rsync(format!(
            "rsync failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    if !dry_run {
        // SQLite would replay a leftover journal into the new database
        for name in ["library.db-wal", "library.db-shm", "library.db-journal"] {
            remove_if_exists(&target.join(name))?;
        }
        std::fs::rename(&snapshot, target.join("library.db"))?;
    }
    Ok(output)
}

fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Check for rsync's `host:path` form: a colon before the first slash.
fn is_remote_spec(target: &Path) -> bool {
    let target = target.to_string_lossy();
    let first = target.split('/').next().unwrap_or_default();
    // a drive letter such as C: is local
    first.find(':').is_some_and(|i| i > 1)
}

/// Reject backup targets that overlap the library. rsync runs with `--delete`, so a target
/// inside the library would delete everything outside it, and a target containing the library
/// would delete its own siblings.
fn validate_backup_target(source: &Path, target: &Path) -> Result<()> {
    let source = resolve_path(source);
    let target = resolve_path(target);

    if target == source {
        return Err(PhotosortError::Rsync(
            "backup target is the library itself".to_string(),
        ));
    }
    if target.starts_with(&source) {
        return Err(PhotosortError::Rsync(format!(
            "backup target {} is inside the library {}; rsync --delete would destroy the library",
            target.display(),
            source.display()
        )));
    }
    if source.starts_with(&target) {
        return Err(PhotosortError::Rsync(format!(
            "backup target {} contains the library {}; rsync --delete would destroy its other contents",
            target.display(),
            source.display()
        )));
    }

    Ok(())
}

/// Ask before backing up into a non-empty directory that is not an earlier backup of this
/// library, since the mirror removes everything in it that is not in the library. Return
/// whether to proceed.
fn confirm_foreign_target(lib: &Library, target: &Path) -> Result<bool> {
    if !target.exists() {
        return Ok(true);
    }
    if std::fs::read_dir(target)?.next().is_none() || is_earlier_backup(lib, target) {
        return Ok(true);
    }

    if target.join("library.db").exists() {
        println!(
            "{} contains a photosort library that is not a known backup of this one.",
            target.display()
        );
    } else {
        println!(
            "{} is not empty and is not an earlier photosort backup.",
            target.display()
        );
    }
    println!("Backup will delete every file in it that is not in the library.");
    Ok(confirm("Continue and delete its current contents?", false)?)
}

/// Check whether the last operation recorded in the target's database is a backup of this
/// library to this path. A backup copies its own history row, so both databases hold it.
fn is_earlier_backup(lib: &Library, target: &Path) -> bool {
    let last = || -> rusqlite::Result<(i64, String, String)> {
        let conn = Connection::open_with_flags(
            target.join("library.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.query_row(
            "SELECT id, target_path, started_at FROM backup_history ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    };
    let Ok((id, path, started_at)) = last() else {
        return false;
    };
    let recorded = lib.database().connection_ref().query_row(
        "SELECT EXISTS (SELECT 1 FROM backup_history
         WHERE id = ?1 AND target_path = ?2 AND started_at = ?3)",
        params![id, path, started_at],
        |r| r.get::<_, bool>(0),
    );
    resolve_path(Path::new(&path)) == target && recorded.unwrap_or(false)
}

/// Resolve `path` to an absolute, symlink-free path, even if its tail does not exist yet.
fn resolve_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut existing = abs.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                existing = parent;
            }
            _ => return abs,
        }
    }
    let mut resolved = existing.canonicalize().unwrap_or_else(|_| existing.to_path_buf());
    resolved.extend(tail.iter().rev());
    resolved
}

/// Parse rsync stats output to extract file count and bytes transferred.
fn parse_rsync_stats(output: &str) -> (usize, u64) {
    let mut files = 0;
    let mut bytes = 0u64;

    for line in output.lines() {
        // Look for "Number of files transferred: X" or "Number of regular files transferred: X"
        if line.contains("files transferred:") {
            if let Some(num) = line.split(':').nth(1) {
                files = num.trim().replace(",", "").parse().unwrap_or(0);
            }
        }
        // Look for "Total transferred file size: X bytes"
        if line.contains("Total transferred file size:") {
            if let Some(num) = line.split(':').nth(1) {
                let num = num.split_whitespace().next().unwrap_or("0");
                bytes = num.replace(",", "").parse().unwrap_or(0);
            }
        }
    }

    (files, bytes)
}

/// Get backup history for a library.
pub fn get_backup_history(lib: &Library) -> Result<Vec<BackupHistoryEntry>> {
    let conn = lib.database().connection_ref();
    let mut stmt = conn.prepare(
        "SELECT id, target_path, started_at, completed_at, files_copied, bytes_copied, status
         FROM backup_history
         ORDER BY started_at DESC
         LIMIT 20"
    )?;

    let rows = stmt.query_map([], |row| {
        Ok(BackupHistoryEntry {
            id: row.get(0)?,
            target_path: row.get(1)?,
            started_at: row.get(2)?,
            completed_at: row.get(3)?,
            files_copied: row.get(4)?,
            bytes_copied: row.get(5)?,
            status: row.get(6)?,
        })
    })?;

    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }

    Ok(entries)
}

/// A backup history entry.
#[derive(Debug)]
pub struct BackupHistoryEntry {
    pub id: i64,
    pub target_path: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub files_copied: i64,
    pub bytes_copied: i64,
    pub status: String,
}

/// Get the count of files changed since last backup.
pub fn files_changed_since_backup(lib: &Library) -> Result<i64> {
    let conn = lib.database().connection_ref();

    // Count media files not in backup_state (never backed up)
    // or where the media was imported after the backup
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM media m
         LEFT JOIN backup_state bs ON m.id = bs.media_id
         WHERE bs.media_id IS NULL
            OR m.imported_at > bs.backed_up_at",
        [],
        |row| row.get(0),
    )?;

    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_rsync_stats() {
        let output = r#"
Number of files: 100
Number of files transferred: 25
Total file size: 1,234,567 bytes
Total transferred file size: 500,000 bytes
        "#;

        let (files, bytes) = parse_rsync_stats(output);
        assert_eq!(files, 25);
        assert_eq!(bytes, 500_000);
    }

    #[test]
    fn test_validate_backup_target() {
        let root = Path::new("/photos");
        assert!(validate_backup_target(root, Path::new("/photos")).is_err());
        assert!(validate_backup_target(root, Path::new("/photos/backup")).is_err());
        assert!(validate_backup_target(root, Path::new("/")).is_err());
        assert!(validate_backup_target(root, Path::new("/backups/photos")).is_ok());
        // a sibling with a shared name prefix is not a parent
        assert!(validate_backup_target(root, Path::new("/photos-backup")).is_ok());
    }

    #[test]
    fn test_is_remote_spec() {
        assert!(is_remote_spec(Path::new("nas:/photos")));
        assert!(is_remote_spec(Path::new("user@nas:photos")));
        assert!(!is_remote_spec(Path::new("/mnt/a:b")));
        assert!(!is_remote_spec(Path::new("./a:b")));
        assert!(!is_remote_spec(Path::new("backups/a:b")));
    }

    #[test]
    fn test_rsync_available() {
        // This test just checks the function runs without panic
        let _ = rsync_available();
    }
}
