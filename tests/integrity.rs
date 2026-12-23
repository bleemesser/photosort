// Regression tests for data loss and database drift
use assert_cmd::Command;
use assert_fs::TempDir;
use predicates::prelude::*;
use predicates::str::contains;
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

fn photosort() -> Command {
    Command::cargo_bin("photosort").unwrap()
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn create(tmp: &TempDir, name: &str) -> PathBuf {
    let lib = tmp.path().join(name);
    photosort().arg("create").arg(&lib).assert().success();
    lib
}

/// Import `files` (name, content) into `lib` from a fresh source directory.
fn import(tmp: &TempDir, lib: &Path, src: &str, files: &[(&str, &str)]) {
    let src = tmp.path().join(src);
    for (name, content) in files {
        write(&src.join(name), content);
    }
    photosort().arg("import").arg(&src).arg(lib).assert().success();
}

fn files(dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .collect()
}

fn find(lib: &Path, name: &str) -> Option<PathBuf> {
    files(lib).into_iter().find(|p| p.file_name().unwrap() == name)
}

fn read(lib: &Path, name: &str) -> String {
    fs::read_to_string(find(lib, name).unwrap_or_else(|| panic!("{name} is missing"))).unwrap()
}

fn query<T: rusqlite::types::FromSql>(lib: &Path, sql: &str) -> T {
    Connection::open(lib.join("library.db"))
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn execute(lib: &Path, sql: &str) {
    Connection::open(lib.join("library.db")).unwrap().execute(sql, []).unwrap();
}

fn push(local: &Path, remote: &Path, stdin: &str) -> assert_cmd::assert::Assert {
    photosort().arg("push").arg(local).arg(remote).write_stdin(stdin.to_string()).assert()
}

fn scan(lib: &Path, stdin: &str) -> assert_cmd::assert::Assert {
    photosort().arg("scan").arg(lib).write_stdin(stdin.to_string()).assert()
}

fn assert_clean(lib: &Path) {
    photosort()
        .args(["scan", "--verify-media"])
        .arg(lib)
        .write_stdin("")
        .assert()
        .success()
        .stdout(contains("Library is clean"));
}

#[test]
fn backup_does_not_erase_another_library() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (create(&tmp, "a"), create(&tmp, "b"));
    import(&tmp, &a, "sa", &[("A.JPG", "a")]);
    import(&tmp, &b, "sb", &[("B.JPG", "b")]);
    write(&b.join("keep.txt"), "keep");

    photosort().arg("backup").arg(&a).arg(&b).write_stdin("").assert().failure();
    assert_eq!(read(&b, "B.JPG"), "b");
    assert!(b.join("keep.txt").exists());
}

#[test]
fn repeated_backup_mirrors_without_prompting() {
    let tmp = TempDir::new().unwrap();
    let a = create(&tmp, "a");
    import(&tmp, &a, "s", &[("A.JPG", "a"), ("B.JPG", "b"), ("B.xmp", "edit")]);
    let target = tmp.path().join("backups/one");

    photosort().arg("backup").arg(&a).arg(&target).write_stdin("").assert().success();
    assert_eq!(read(&target, "B.xmp"), "edit");

    fs::remove_file(find(&a, "A.JPG").unwrap()).unwrap();
    scan(&a, "R\n").success();
    photosort().arg("backup").arg(&a).arg(&target).write_stdin("").assert().success();
    assert!(find(&target, "A.JPG").is_none());
    let stray: Vec<_> = files(&target)
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("library.db") && !p.ends_with("library.db"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
    assert_eq!(query::<i64>(&target, "SELECT COUNT(*) FROM media"), 1);
    assert_clean(&target);
}

#[cfg(unix)]
#[test]
fn failed_backup_deletes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let a = create(&tmp, "a");
    import(&tmp, &a, "s", &[("A.JPG", "a"), ("B.JPG", "b")]);
    let target = tmp.path().join("target");
    photosort().arg("backup").arg(&a).arg(&target).assert().success();

    fs::remove_file(find(&a, "A.JPG").unwrap()).unwrap();
    let b = find(&a, "B.JPG").unwrap();
    fs::write(&b, "longer content").unwrap();
    fs::set_permissions(&b, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&b).is_ok() {
        return; // running as root
    }
    photosort().arg("backup").arg(&a).arg(&target).assert().failure();
    assert_eq!(read(&target, "A.JPG"), "a");
    assert_eq!(read(&target, "B.JPG"), "b");
    assert!(!target.join(".library.db.photosort-partial").exists());
    let failed = "SELECT COUNT(*) FROM backup_history WHERE status = 'failed'";
    assert_eq!(query::<i64>(&a, failed), 1);
}

#[test]
fn backup_dry_run_creates_nothing() {
    let tmp = TempDir::new().unwrap();
    let a = create(&tmp, "a");
    let target = tmp.path().join("deep/er/target");
    photosort().args(["backup", "--dry-run"]).arg(&a).arg(&target).assert().success();
    assert!(!tmp.path().join("deep").exists());
}

#[test]
fn backup_rejects_remote_target() {
    let tmp = TempDir::new().unwrap();
    let a = create(&tmp, "a");
    photosort()
        .current_dir(tmp.path())
        .arg("backup")
        .arg(&a)
        .arg("host.invalid:/photos")
        .assert()
        .failure()
        .stderr(contains("local"));
    assert!(!tmp.path().join("host.invalid:").exists());
}

#[test]
fn push_keeps_untracked_remote_sidecar() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &remote, "sr", &[("A.JPG", "a")]);
    import(&tmp, &local, "sl", &[("A.JPG", "a"), ("A.xmp", "local edit")]);
    let theirs = find(&remote, "A.JPG").unwrap().with_file_name("A.xmp");
    fs::write(&theirs, "remote edit").unwrap();

    push(&local, &remote, "").success();
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "remote edit");
    push(&local, &remote, "L\n").success();
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "local edit");
    assert_clean(&remote);
}

#[test]
fn push_does_not_overwrite_unscanned_remote_edit() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "sl", &[("A.JPG", "a"), ("A.xmp", "v1")]);
    push(&local, &remote, "").success();

    fs::write(find(&remote, "A.xmp").unwrap(), "remote edit").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(find(&local, "A.xmp").unwrap(), "local edit").unwrap();
    scan(&local, "y\n").success();

    push(&local, &remote, "").success();
    assert_eq!(read(&remote, "A.xmp"), "remote edit");
}

#[test]
fn push_sends_newer_sidecar_without_prompting() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "sl", &[("A.JPG", "a"), ("A.xmp", "v1")]);
    push(&local, &remote, "").success();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(find(&local, "A.xmp").unwrap(), "version 2").unwrap();

    push(&local, &remote, "").success();
    assert_eq!(read(&remote, "A.xmp"), "version 2");
    assert_clean(&remote);
}

#[test]
fn push_does_not_register_missing_sidecar() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "sl", &[("A.JPG", "a"), ("A.xmp", "edit")]);
    fs::remove_file(find(&local, "A.xmp").unwrap()).unwrap();

    push(&local, &remote, "").success();
    assert_eq!(read(&remote, "A.JPG"), "a");
    assert_eq!(query::<i64>(&remote, "SELECT COUNT(*) FROM sidecars"), 0);
}

#[test]
fn push_refuses_media_that_drifted_from_its_hash() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "sl", &[("A.JPG", "a"), ("B.JPG", "b")]);
    fs::write(find(&local, "A.JPG").unwrap(), "corrupted").unwrap();

    push(&local, &remote, "").failure();
    assert!(find(&remote, "A.JPG").is_none());
    assert_eq!(read(&remote, "B.JPG"), "b");
    assert_clean(&remote);
}

#[test]
fn push_prompts_when_contents_differ_at_equal_timestamps() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "sl", &[("A.JPG", "a"), ("A.xmp", "local")]);
    import(&tmp, &remote, "sr", &[("A.JPG", "a"), ("A.xmp", "remote")]);
    for lib in [&local, &remote] {
        execute(lib, "UPDATE sidecars SET modified_at = '2024:01:01 12:00:00.0+00:00'");
    }
    push(&local, &remote, "").success().stdout(contains("Conflict for A.JPG"));
    assert_eq!(read(&remote, "A.xmp"), "remote");
}

#[test]
fn push_sends_media_sharing_an_identical_sidecar() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "s1", &[("A.DNG", "raw"), ("A.xmp", "edit")]);
    push(&local, &remote, "").success();
    import(&tmp, &local, "s2", &[("A.JPG", "jpg"), ("A.xmp", "edit")]);

    push(&local, &remote, "").success();
    assert_eq!(read(&remote, "A.JPG"), "jpg");
    assert_clean(&remote);
}

#[test]
fn import_restores_missing_library_file() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a")]);
    fs::remove_file(find(&lib, "A.JPG").unwrap()).unwrap();
    import(&tmp, &lib, "s", &[]);
    assert_eq!(read(&lib, "A.JPG"), "a");
    assert_clean(&lib);
}

#[test]
fn import_adds_new_sidecar_to_existing_media() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a")]);
    import(&tmp, &lib, "s", &[("A.xmp", "edit")]);
    assert_eq!(read(&lib, "A.xmp"), "edit");
    assert_eq!(query::<i64>(&lib, "SELECT COUNT(*) FROM sidecars"), 1);
    assert_clean(&lib);
}

#[test]
fn import_reports_sidecar_that_differs_from_the_library() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s1", &[("A.JPG", "a"), ("A.xmp", "library edit")]);
    let src = tmp.path().join("s2");
    write(&src.join("A.JPG"), "a");
    write(&src.join("A.xmp"), "other edit");
    photosort()
        .arg("import")
        .arg(&src)
        .arg(&lib)
        .assert()
        .success()
        .stdout(contains("different edits"));
    assert_eq!(read(&lib, "A.xmp"), "library edit");
}

#[test]
fn import_does_not_reuse_the_path_of_a_missing_file() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s1", &[("A.JPG", "first")]);
    fs::remove_file(find(&lib, "A.JPG").unwrap()).unwrap();
    import(&tmp, &lib, "s2", &[("A.JPG", "second")]);
    let paths: i64 = query(&lib, "SELECT COUNT(DISTINCT relpath || '/' || filename) FROM media");
    assert_eq!(paths, 2);
}

#[test]
fn import_keeps_both_edits_without_input() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(
        &tmp,
        &lib,
        "s",
        &[("1/A.JPG", "a"), ("1/A.xmp", "one"), ("2/A.JPG", "a"), ("2/A.xmp", "two")],
    );
    let mut edits: Vec<String> = files(&lib)
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "xmp"))
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    edits.sort();
    assert_eq!(edits, ["one", "two"]);
}

#[test]
fn import_finds_uppercase_sidecar() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("IMG_1.HEIC", "a"), ("IMG_1.AAE", "edit")]);
    assert_eq!(query::<i64>(&lib, "SELECT COUNT(*) FROM sidecars"), 1);
    assert_clean(&lib);
}

#[test]
fn import_preserves_modification_time() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    let src = tmp.path().join("s/A.PNG");
    write(&src, "a");
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    fs::File::open(&src).unwrap().set_modified(mtime).unwrap();
    import(&tmp, &lib, "s", &[]);
    let copied = fs::metadata(find(&lib, "A.PNG").unwrap()).unwrap();
    assert_eq!(copied.modified().unwrap(), mtime);
}

#[cfg(unix)]
#[test]
fn import_fails_when_a_source_file_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    let src = tmp.path().join("s");
    write(&src.join("A.JPG"), "a");
    write(&src.join("A.xmp"), "edit");
    let xmp = src.join("A.xmp");
    fs::set_permissions(&xmp, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&xmp).is_ok() {
        return; // running as root
    }
    photosort().arg("import").arg(&src).arg(&lib).assert().failure();
    assert_eq!(read(&lib, "A.JPG"), "a");
}

#[test]
fn scan_registers_new_sidecar() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a")]);
    fs::write(find(&lib, "A.JPG").unwrap().with_file_name("A.xmp"), "edit").unwrap();
    scan(&lib, "").success();
    assert_eq!(query::<i64>(&lib, "SELECT COUNT(*) FROM sidecars"), 1);
    assert_clean(&lib);
}

#[test]
fn scan_reports_directory_in_place_of_media() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a")]);
    let path = find(&lib, "A.JPG").unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    scan(&lib, "").success().stdout(contains("Library is clean").not());
}

#[test]
fn scan_changes_nothing_at_end_of_input() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a"), ("A.xmp", "edit"), ("B.JPG", "b"), ("B.xmp", "e")]);
    let before: String = query(&lib, "SELECT group_concat(hash) FROM (SELECT hash FROM media UNION ALL SELECT hash FROM sidecars)");
    fs::write(find(&lib, "A.JPG").unwrap(), "corrupted").unwrap();
    fs::write(find(&lib, "A.xmp").unwrap(), "corrupted").unwrap();
    fs::remove_file(find(&lib, "B.xmp").unwrap()).unwrap();
    photosort()
        .args(["scan", "--verify-media"])
        .arg(&lib)
        .write_stdin("")
        .assert()
        .success();
    let after: String = query(&lib, "SELECT group_concat(hash) FROM (SELECT hash FROM media UNION ALL SELECT hash FROM sidecars)");
    assert_eq!(before, after);
}

#[test]
fn scan_updates_modified_sidecar_size() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a"), ("A.xmp", "edit")]);
    fs::write(find(&lib, "A.xmp").unwrap(), "a longer edit").unwrap();
    scan(&lib, "y\n").success();
    assert_eq!(query::<i64>(&lib, "SELECT file_size FROM sidecars"), 13);
}

#[test]
fn scan_moves_sidecar_with_renamed_media() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a"), ("A.xmp", "edit")]);
    let path = find(&lib, "A.JPG").unwrap();
    fs::rename(&path, path.with_file_name("new.JPG")).unwrap();
    // R removes missing records, which must not include the renamed photo
    scan(&lib, "R\n").success();
    assert_eq!(read(&lib, "new.xmp"), "edit");
    assert_eq!(query::<String>(&lib, "SELECT filename FROM sidecars"), "new.xmp");
    assert_eq!(query::<i64>(&lib, "SELECT id FROM media"), 1);
    assert_clean(&lib);
}

#[test]
fn scan_copies_shared_sidecar_for_renamed_media() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a"), ("A.DNG", "raw"), ("A.xmp", "edit")]);
    let path = find(&lib, "A.JPG").unwrap();
    fs::rename(&path, path.with_file_name("new.JPG")).unwrap();
    scan(&lib, "").success();
    assert_eq!(read(&lib, "new.xmp"), "edit");
    assert_eq!(read(&lib, "A.xmp"), "edit");
    assert_clean(&lib);
}

#[test]
fn scan_registers_keep_both_copy_again() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    let src = tmp.path().join("s");
    for (dir, edit) in [("1", "one"), ("2", "two")] {
        write(&src.join(dir).join("A.JPG"), "a");
        write(&src.join(dir).join("A.xmp"), edit);
    }
    photosort().arg("import").arg(&src).arg(&lib).write_stdin("B\n").assert().success();
    execute(&lib, "DELETE FROM sidecars WHERE media_id IN (SELECT id FROM media WHERE hash LIKE '%-alt')");
    execute(&lib, "DELETE FROM media WHERE hash LIKE '%-alt'");
    scan(&lib, "").success();
    assert_eq!(query::<i64>(&lib, "SELECT COUNT(*) FROM media"), 2);
    assert_clean(&lib);
}

#[test]
fn search_table_truncates_unicode_names() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    let name = format!("{}.JPG", "\u{e9}".repeat(50));
    import(&tmp, &lib, "s", &[(&name, "a")]);
    photosort().args(["search", "--output", "table"]).arg(&lib).assert().success();
}

#[test]
fn search_rejects_filters_it_cannot_parse() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    for args in [["--size", ">big"], ["--date", "January"], ["--date", "2024-1-5"]] {
        photosort().arg("search").args(args).arg(&lib).assert().failure();
    }
    photosort().args(["search", "--size", ">1.5GB"]).arg(&lib).assert().success();
}

/// Put `ssh` and `scp` stand-ins that run on this machine first in PATH.
#[cfg(unix)]
fn fake_ssh_path(tmp: &TempDir) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    let bin = tmp.path().join("bin");
    let scripts = [
        ("ssh", "#!/bin/sh\nshift\nexec sh -c \"$*\"\n"),
        ("scp", "#!/bin/sh\nexec cp \"${1#fake:}\" \"${2#fake:}\"\n"),
    ];
    for (name, body) in scripts {
        write(&bin.join(name), body);
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap());
    path
}

#[cfg(unix)]
fn ssh_push(tmp: &TempDir, local: &Path, remote: &Path, stdin: &str) -> assert_cmd::assert::Assert {
    photosort()
        .env("PATH", fake_ssh_path(tmp))
        .arg("push")
        .arg(local)
        .arg(format!("fake:{}", remote.display()))
        .write_stdin(stdin.to_string())
        .assert()
}

#[cfg(unix)]
#[test]
fn ssh_push_copies_and_registers() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "my remote"));
    import(&tmp, &local, "s", &[("it's A.JPG", "a"), ("it's A.xmp", "edit"), ("B.JPG", "b")]);
    ssh_push(&tmp, &local, &remote, "").success();
    assert_eq!(read(&remote, "it's A.xmp"), "edit");
    assert_eq!(query::<i64>(&remote, "SELECT COUNT(*) FROM media"), 2);
    assert_clean(&remote);
}

#[cfg(unix)]
#[test]
fn ssh_push_keeps_untracked_remote_sidecar() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &remote, "sr", &[("A.JPG", "a")]);
    import(&tmp, &local, "sl", &[("A.JPG", "a"), ("A.xmp", "local edit")]);
    let theirs = find(&remote, "A.JPG").unwrap().with_file_name("A.xmp");
    fs::write(&theirs, "remote edit").unwrap();
    ssh_push(&tmp, &local, &remote, "").success();
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "remote edit");
}

#[cfg(unix)]
#[test]
fn ssh_push_fails_when_a_transfer_fails() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "s", &[("A.JPG", "a")]);
    let rsync = tmp.path().join("bin/rsync");
    write(&rsync, "#!/bin/sh\nexit 12\n");
    fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();
    ssh_push(&tmp, &local, &remote, "").failure();
    let completed = "SELECT COUNT(*) FROM backup_history WHERE status = 'completed'";
    assert_eq!(query::<i64>(&local, completed), 0);
}

#[cfg(unix)]
#[test]
fn ssh_push_stops_early_when_the_remote_has_a_pending_wal() {
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "s", &[("A.JPG", "a")]);
    let conn = Connection::open(remote.join("library.db")).unwrap();
    conn.execute("INSERT INTO backup_history (target_path, started_at, status) VALUES ('x', 'x', 'failed')", [])
        .unwrap();
    assert!(fs::metadata(remote.join("library.db-wal")).unwrap().len() > 0);
    ssh_push(&tmp, &local, &remote, "").failure();
    assert!(find(&remote, "A.JPG").is_none());
}

#[cfg(unix)]
#[test]
fn ssh_push_does_not_register_a_corrupted_transfer() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let (local, remote) = (create(&tmp, "local"), create(&tmp, "remote"));
    import(&tmp, &local, "s", &[("A.JPG", "a"), ("A.xmp", "edit")]);
    let rsync = tmp.path().join("bin/rsync");
    write(&rsync, "#!/bin/sh\nfor last; do :; done\nprintf damaged > \"${last#fake:}\"\n");
    fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();
    ssh_push(&tmp, &local, &remote, "").failure();
    assert_eq!(query::<i64>(&remote, "SELECT COUNT(*) FROM media"), 0);
    assert_eq!(query::<i64>(&remote, "SELECT COUNT(*) FROM sidecars"), 0);
}

#[test]
fn commands_wait_for_the_library_lock() {
    let tmp = TempDir::new().unwrap();
    let (lib, other) = (create(&tmp, "lib"), create(&tmp, "other"));
    import(&tmp, &lib, "s", &[("A.JPG", "a")]);
    let src = tmp.path().join("s");
    let target = tmp.path().join("target");
    let lock = fs::File::create(lib.join(".photosort.lock")).unwrap();
    lock.lock().unwrap();
    for args in [
        vec!["import".as_ref(), src.as_os_str(), lib.as_os_str()],
        vec!["scan".as_ref(), lib.as_os_str()],
        vec!["backup".as_ref(), lib.as_os_str(), target.as_os_str()],
        vec!["push".as_ref(), lib.as_os_str(), other.as_os_str()],
        vec!["push".as_ref(), other.as_os_str(), lib.as_os_str()],
    ] {
        photosort().args(args).assert().failure().stderr(contains("another photosort"));
    }
    drop(lock);
    scan(&lib, "").success();
}

#[test]
fn scan_removes_unfinished_copies() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    import(&tmp, &lib, "s", &[("A.JPG", "a")]);
    let partial = find(&lib, "A.JPG").unwrap().with_file_name(".1-0.photosort-partial");
    fs::write(&partial, "half").unwrap();
    scan(&lib, "").success();
    assert!(!partial.exists());
    assert_eq!(read(&lib, "A.JPG"), "a");
}

#[test]
fn push_rejects_the_library_itself() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    push(&lib, &lib, "").failure().stderr(contains("local library itself"));
}

/// Build a PATH with every tool photosort needs except exiftool.
#[cfg(unix)]
fn path_without_exiftool(tmp: &TempDir) -> PathBuf {
    let bin = tmp.path().join("empty-bin");
    fs::create_dir_all(&bin).unwrap();
    bin
}

#[cfg(unix)]
#[test]
fn missing_exiftool_stops_import_and_scan() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    write(&tmp.path().join("s/A.JPG"), "a");
    let bin = path_without_exiftool(&tmp);
    photosort()
        .env("PATH", &bin)
        .arg("import")
        .arg(tmp.path().join("s"))
        .arg(&lib)
        .assert()
        .failure()
        .stderr(contains("exiftool was not found"));
    assert!(find(&lib, "A.JPG").is_none());

    write(&lib.join("images/2024/01-01/B.JPG"), "b");
    photosort().env("PATH", &bin).arg("scan").arg(&lib).assert().failure();
    assert_eq!(query::<i64>(&lib, "SELECT COUNT(*) FROM media"), 0);
    scan(&lib, "").success();
    assert_eq!(query::<i64>(&lib, "SELECT COUNT(*) FROM media"), 1);
}

fn exiftool(args: &[&str], file: &Path) {
    let status = std::process::Command::new("exiftool")
        .args(["-q", "-overwrite_original"])
        .args(args)
        .arg(file)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn import_files_photos_by_capture_date() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    photosort().arg("import").arg("tests/fixtures").arg(&lib).assert().success();
    for path in [
        "2024/05-17/IMG_8040.HEIC",
        "2024/05-21/IMG_8546.DNG",
        "2024/05-21/_DSC6936-2.NEF",
        "2024/05-21/_DSC6936-2.xmp",
        "2024/05-22/_DSCE7023.JPG",
        "2024/05-19/IMG_E8109.JPG",
    ] {
        assert!(lib.join("images").join(path).is_file(), "{path}");
    }
}

#[test]
fn import_reads_numeric_camera_model() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    let src = tmp.path().join("s/A.JPG");
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    fs::copy("tests/fixtures/_DSCE7023.JPG", &src).unwrap();
    exiftool(&["-Model=300"], &src);
    import(&tmp, &lib, "s", &[]);
    assert!(lib.join("images/2024/05-22/A.JPG").is_file());
    assert_eq!(query::<String>(&lib, "SELECT camera_model FROM media"), "300");
}

#[cfg(unix)]
#[test]
fn import_files_videos_by_local_date() {
    let tmp = TempDir::new().unwrap();
    let lib = create(&tmp, "lib");
    let src = tmp.path().join("s");
    // 01:30 UTC on July 2 is still July 1 in Los Angeles
    let video = fs::read("tests/fixtures/utc.mov").unwrap();
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("utc.mov"), &video).unwrap();
    // 13:30 on July 2 in Tokyo, where the phone was
    fs::write(src.join("phone.mov"), &video).unwrap();
    exiftool(
        &["-Keys:CreationDate=2024:07:02 13:30:00+09:00"],
        &src.join("phone.mov"),
    );
    // the clock was never set, so the file date applies
    fs::write(src.join("unset.mov"), &video).unwrap();
    exiftool(
        &["-CreateDate=0000:00:00 00:00:00", "-MediaCreateDate=0000:00:00 00:00:00"],
        &src.join("unset.mov"),
    );
    // 02:00 UTC on July 11, 2023
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_689_040_800);
    fs::File::open(src.join("unset.mov")).unwrap().set_modified(mtime).unwrap();

    photosort()
        .env("TZ", "America/Los_Angeles")
        .arg("import")
        .arg(&src)
        .arg(&lib)
        .assert()
        .success();
    for path in ["2024/07-01/utc.mov", "2024/07-02/phone.mov", "2023/07-10/unset.mov"] {
        assert!(lib.join("videos").join(path).is_file(), "{path}: {:?}", files(&lib));
    }
    let created: String = query(&lib, "SELECT created_at FROM media WHERE filename = 'utc.mov'");
    assert_eq!(created, "2024:07:01 18:30:00.0-07:00");
}
