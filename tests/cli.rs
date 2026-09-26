// E2E tests for the photosort CLI commands
use assert_cmd::Command;
use assert_fs::prelude::*;
use predicates::prelude::*;
use std::path::{Path, PathBuf};

mod common;
use common::{get_test_photos_dir, setup_test_library};

#[test]
fn test_create_command() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = temp_dir.child("new_library");

    let mut cmd = Command::cargo_bin("photosort").unwrap();
    cmd.arg("create")
        .arg(library_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("Created library at"));

    assert!(library_dir.join("library.db").exists());
    assert!(library_dir.join("images").exists());
    assert!(library_dir.join("videos").exists());
}

#[test]
fn test_import_command() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = setup_test_library(&temp_dir);
    let photo_dir = get_test_photos_dir();

    let mut cmd = Command::cargo_bin("photosort").unwrap();
    cmd.arg("import")
        .arg(photo_dir)
        .arg(library_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("images imported"));

    // Verify files were copied to the new structure
    // Images should be in images/YYYY/MM-DD/
    assert!(library_dir.child("images").exists());
}

#[test]
fn test_info_command() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = setup_test_library(&temp_dir);

    // Check info on an empty library
    let mut cmd = Command::cargo_bin("photosort").unwrap();
    cmd.arg("info")
        .arg(library_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("0 images"));

    // Import photos and check again
    let photo_dir = get_test_photos_dir();
    let mut import_cmd = Command::cargo_bin("photosort").unwrap();
    import_cmd
        .arg("import")
        .arg(photo_dir)
        .arg(library_dir.path())
        .assert()
        .success();

    let mut info_cmd_after_import = Command::cargo_bin("photosort").unwrap();
    info_cmd_after_import
        .arg("info")
        .arg(library_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("images"));
}

#[test]
fn test_stats_command() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = setup_test_library(&temp_dir);
    let photo_dir = get_test_photos_dir();

    // Import photos first
    let mut import_cmd = Command::cargo_bin("photosort").unwrap();
    import_cmd
        .arg("import")
        .arg(photo_dir)
        .arg(library_dir.path())
        .assert()
        .success();

    // Check stats
    let mut cmd = Command::cargo_bin("photosort").unwrap();
    cmd.arg("stats")
        .arg(library_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("Images:"))
        .stdout(predicate::str::contains("Videos:"))
        .stdout(predicate::str::contains("Sidecars:"));
}

#[test]
fn test_scan_command() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = setup_test_library(&temp_dir);

    // Scan command (currently just prints "not yet implemented")
    let mut cmd = Command::cargo_bin("photosort").unwrap();
    cmd.arg("scan")
        .arg(library_dir.path())
        .assert()
        .success();
}

#[test]
fn test_dry_run_import() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = setup_test_library(&temp_dir);
    let photo_dir = get_test_photos_dir();

    let mut cmd = Command::cargo_bin("photosort").unwrap();
    cmd.arg("import")
        .arg(photo_dir)
        .arg(library_dir.path())
        .arg("--dry-run")
        .assert()
        .success()
        .stdout(predicate::str::contains("DRY RUN"));

    // Library should still be empty after dry run
    let mut info_cmd = Command::cargo_bin("photosort").unwrap();
    info_cmd
        .arg("info")
        .arg(library_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("0 images"));
}

#[test]
fn test_import_does_not_overwrite_colliding_filename() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = setup_test_library(&temp_dir);

    let original = get_test_photos_dir().join("_DSCE7023.JPG");

    let first_src = temp_dir.child("first");
    first_src.create_dir_all().unwrap();
    std::fs::copy(&original, first_src.join("_DSCE7023.JPG")).unwrap();

    // Same name and same EXIF date, different content, so it lands on the same path
    let second_src = temp_dir.child("second");
    second_src.create_dir_all().unwrap();
    let mut altered = std::fs::read(&original).unwrap();
    altered.push(0);
    std::fs::write(second_src.join("_DSCE7023.JPG"), &altered).unwrap();

    for src in [first_src.path(), second_src.path()] {
        Command::cargo_bin("photosort")
            .unwrap()
            .arg("import")
            .arg(src)
            .arg(library_dir.path())
            .assert()
            .success();
    }

    let mut found: Vec<String> = walkdir::WalkDir::new(library_dir.child("images").path())
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    found.sort();

    assert_eq!(found, vec!["_DSCE7023-1.JPG", "_DSCE7023.JPG"]);

    Command::cargo_bin("photosort")
        .unwrap()
        .arg("info")
        .arg(library_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("2 images"));
}

#[test]
fn test_colliding_media_renames_its_sidecars_together() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let library_dir = setup_test_library(&temp_dir);
    let fixtures = get_test_photos_dir();

    let first_src = temp_dir.child("first");
    first_src.create_dir_all().unwrap();
    let second_src = temp_dir.child("second");
    second_src.create_dir_all().unwrap();

    for name in ["_DSC6936-2.NEF", "_DSC6936-2.xmp", "_DSC6936-2.photo-edit"] {
        std::fs::copy(fixtures.join(name), first_src.join(name)).unwrap();
        let mut altered = std::fs::read(fixtures.join(name)).unwrap();
        altered.push(0);
        std::fs::write(second_src.join(name), &altered).unwrap();
    }

    for src in [first_src.path(), second_src.path()] {
        Command::cargo_bin("photosort")
            .unwrap()
            .arg("import")
            .arg(src)
            .arg(library_dir.path())
            .assert()
            .success();
    }

    let mut found: Vec<String> = walkdir::WalkDir::new(library_dir.child("images").path())
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    found.sort();

    // the second copy keeps its media and sidecars on a matching stem
    assert_eq!(
        found,
        vec![
            "_DSC6936-2-1.NEF",
            "_DSC6936-2-1.photo-edit",
            "_DSC6936-2-1.xmp",
            "_DSC6936-2.NEF",
            "_DSC6936-2.photo-edit",
            "_DSC6936-2.xmp",
        ]
    );
}

fn find_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            find_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn library_media(library: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    find_files(&library.join("images"), &mut files);
    files
}

#[test]
fn test_import_reuses_untracked_identical_file() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let src = temp_dir.child("src");
    src.create_dir_all().unwrap();
    src.child("_DSCE7023.JPG")
        .write_file(&get_test_photos_dir().join("_DSCE7023.JPG"))
        .unwrap();

    let first = temp_dir.child("first");
    Command::cargo_bin("photosort").unwrap().arg("create").arg(first.path()).assert().success();
    Command::cargo_bin("photosort").unwrap()
        .arg("import").arg(src.path()).arg(first.path())
        .assert().success();
    let imported = library_media(first.path());
    assert_eq!(imported.len(), 1);
    let rel = imported[0].strip_prefix(first.path()).unwrap();

    // a copy left on disk by an earlier failed import, but not in the database
    let second = temp_dir.child("second");
    Command::cargo_bin("photosort").unwrap().arg("create").arg(second.path()).assert().success();
    let stray = second.path().join(rel);
    std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
    std::fs::copy(&imported[0], &stray).unwrap();

    Command::cargo_bin("photosort").unwrap()
        .arg("import").arg(src.path()).arg(second.path())
        .assert().success();
    assert_eq!(library_media(second.path()), vec![stray]);
}

#[test]
fn test_import_names_differing_only_in_case_do_not_collide() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let jpg = std::fs::read(get_test_photos_dir().join("_DSCE7023.JPG")).unwrap();
    let a = temp_dir.child("src/a/IMG_0001.JPG");
    let b = temp_dir.child("src/b/img_0001.jpg");
    a.write_binary(&jpg).unwrap();
    // trailing bytes after the JPEG end marker change the hash but not the EXIF date
    let mut altered = jpg.clone();
    altered.extend_from_slice(b"different");
    b.write_binary(&altered).unwrap();

    let library_dir = setup_test_library(&temp_dir);
    Command::cargo_bin("photosort").unwrap()
        .arg("import").arg(temp_dir.child("src").path()).arg(library_dir.path())
        .assert().success();

    let files = library_media(library_dir.path());
    assert_eq!(files.len(), 2, "{files:?}");
    let contents: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
    assert!(contents.contains(&jpg) && contents.contains(&altered));
}

fn photosort() -> Command {
    Command::cargo_bin("photosort").unwrap()
}

fn find_named(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut files = Vec::new();
    find_files(dir, &mut files);
    files.into_iter().find(|p| p.file_name().unwrap() == name)
}

#[test]
fn test_import_from_inside_library_keeps_file_intact() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let src = temp_dir.child("src");
    src.child("_DSCE7023.JPG")
        .write_file(&get_test_photos_dir().join("_DSCE7023.JPG"))
        .unwrap();

    let first = temp_dir.child("first");
    photosort().arg("create").arg(first.path()).assert().success();
    photosort().arg("import").arg(src.path()).arg(first.path()).assert().success();
    let rel = library_media(first.path())[0]
        .strip_prefix(first.path())
        .unwrap()
        .to_path_buf();

    // an untracked file already at its own destination, imported from the library itself
    let second = temp_dir.child("second");
    photosort().arg("create").arg(second.path()).assert().success();
    let stray = second.path().join(&rel);
    std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
    std::fs::copy(first.path().join(&rel), &stray).unwrap();
    let size = std::fs::metadata(&stray).unwrap().len();

    photosort()
        .arg("import")
        .arg(second.child("images").path())
        .arg(second.path())
        .assert()
        .success();
    assert_eq!(std::fs::metadata(&stray).unwrap().len(), size);
}

/// Build a remote library holding a different JPG as `_DSCE7023.JPG` and the fixture JPG
/// renamed to `_DSCE7023-1.JPG`, and a local library holding the fixture JPG with an xmp.
fn setup_renamed_remote(temp_dir: &assert_fs::TempDir) -> (PathBuf, PathBuf) {
    let jpg = std::fs::read(get_test_photos_dir().join("_DSCE7023.JPG")).unwrap();
    let mut altered = jpg.clone();
    altered.extend_from_slice(b"different");

    let remote = temp_dir.child("remote");
    photosort().arg("create").arg(remote.path()).assert().success();
    temp_dir.child("r1/_DSCE7023.JPG").write_binary(&altered).unwrap();
    temp_dir.child("r1/_DSCE7023.xmp").write_str("remote edits").unwrap();
    temp_dir.child("r2/_DSCE7023.JPG").write_binary(&jpg).unwrap();
    for src in ["r1", "r2"] {
        photosort().arg("import").arg(temp_dir.child(src).path()).arg(remote.path()).assert().success();
    }

    let local = temp_dir.child("local");
    photosort().arg("create").arg(local.path()).assert().success();
    temp_dir.child("l/_DSCE7023.JPG").write_binary(&jpg).unwrap();
    temp_dir.child("l/_DSCE7023.xmp").write_str("local edits").unwrap();
    photosort().arg("import").arg(temp_dir.child("l").path()).arg(local.path()).assert().success();

    (local.path().to_path_buf(), remote.path().to_path_buf())
}

#[test]
fn test_push_places_sidecar_next_to_remote_copy() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let (local, remote) = setup_renamed_remote(&temp_dir);

    photosort().arg("push").arg(&local).arg(&remote).assert().success();

    // the other photo's sidecar is untouched and ours follows the renamed remote media
    let theirs = find_named(&remote.join("images"), "_DSCE7023.xmp").unwrap();
    assert_eq!(std::fs::read_to_string(theirs).unwrap(), "remote edits");
    let ours = find_named(&remote.join("images"), "_DSCE7023-1.xmp").unwrap();
    assert_eq!(std::fs::read_to_string(ours).unwrap(), "local edits");

    photosort().arg("scan").arg(&remote).write_stdin("").assert().success()
        .stdout(predicate::str::contains("Library is clean"));
}

#[test]
fn test_push_skips_new_media_whose_sidecar_path_is_taken() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let jpg = std::fs::read(get_test_photos_dir().join("_DSCE7023.JPG")).unwrap();
    let mut altered = jpg.clone();
    altered.extend_from_slice(b"different");

    // the remote has a different photo with the same stem and its own sidecar
    let remote = temp_dir.child("remote");
    photosort().arg("create").arg(remote.path()).assert().success();
    temp_dir.child("r/_DSCE7023.DNG").write_binary(&altered).unwrap();
    temp_dir.child("r/_DSCE7023.xmp").write_str("remote edits").unwrap();
    photosort().arg("import").arg(temp_dir.child("r").path()).arg(remote.path()).assert().success();

    let local = temp_dir.child("local");
    photosort().arg("create").arg(local.path()).assert().success();
    temp_dir.child("l/_DSCE7023.JPG").write_binary(&jpg).unwrap();
    temp_dir.child("l/_DSCE7023.xmp").write_str("local edits").unwrap();
    photosort().arg("import").arg(temp_dir.child("l").path()).arg(local.path()).assert().success();

    photosort()
        .arg("push")
        .arg(local.path())
        .arg(remote.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("1 media skipped"));

    let theirs = find_named(&remote.child("images"), "_DSCE7023.xmp").unwrap();
    assert_eq!(std::fs::read_to_string(theirs).unwrap(), "remote edits");
    assert!(find_named(&remote.child("images"), "_DSCE7023.JPG").is_none());
}
