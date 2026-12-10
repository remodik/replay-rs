#[path = "../src/clip_rename.rs"]
mod clip_rename;

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::Barrier;

use clip_rename::rename_no_clobber;

struct TempDir(PathBuf);

impl TempDir {
    fn new(test: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("replay-rs-rename-{test}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn case_only_rename_uses_the_actual_filesystem() {
    let dir = TempDir::new("case-only");
    let source = dir.0.join("clip.mp4");
    let target = dir.0.join("Clip.mp4");
    fs::write(&source, b"source").unwrap();

    let case_insensitive = target.try_exists().unwrap();
    match rename_no_clobber(&source, &target) {
        Ok(()) => {}
        // On Linux the filesystem can resolve both names to the same entry
        // and still reject RENAME_NOREPLACE when that entry occupies the target.
        Err(err) if cfg!(target_os = "linux") && case_insensitive => {
            assert_eq!(err.kind(), ErrorKind::Unsupported);
            assert_eq!(fs::read(&source).unwrap(), b"source");
            assert_eq!(fs::read(&target).unwrap(), b"source");
            assert_eq!(
                fs::read_dir(&dir.0)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name(),
                "clip.mp4"
            );
            return;
        }
        Err(err) => panic!("case-only rename failed: {err}"),
    }
    assert_eq!(fs::read(&target).unwrap(), b"source");
    let entries: Vec<_> = fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["Clip.mp4"]);
    assert_eq!(source.try_exists().unwrap(), case_insensitive);
}

#[test]
fn existing_target_keeps_both_files() {
    let dir = TempDir::new("collision");
    let source = dir.0.join("clip.mp4");
    let case_variant = dir.0.join("Clip.mp4");
    fs::write(&source, b"source").unwrap();
    let target = if case_variant.try_exists().unwrap() {
        // On this filesystem distinct names are needed for two distinct files.
        dir.0.join("other.mp4")
    } else {
        case_variant
    };
    fs::write(&target, b"target").unwrap();

    assert_eq!(
        rename_no_clobber(&source, &target).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert_eq!(fs::read(&target).unwrap(), b"target");
}

#[test]
fn concurrent_destination_creation_has_one_winner() {
    let dir = TempDir::new("concurrent");
    for attempt in 0..32 {
        let source = dir.0.join(format!("clip-{attempt}.mp4"));
        let target = dir.0.join(format!("target-{attempt}.mp4"));
        fs::write(&source, b"source").unwrap();
        let start = Barrier::new(2);
        let (renamed, created) = std::thread::scope(|scope| {
            let creator = scope.spawn(|| {
                start.wait();
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)?
                    .write_all(b"target")
            });
            start.wait();
            (rename_no_clobber(&source, &target), creator.join().unwrap())
        });

        match created {
            Ok(()) => {
                assert_eq!(renamed.unwrap_err().kind(), ErrorKind::AlreadyExists);
                assert_eq!(fs::read(&source).unwrap(), b"source");
                assert_eq!(fs::read(&target).unwrap(), b"target");
            }
            Err(err) => {
                assert_eq!(err.kind(), ErrorKind::AlreadyExists);
                renamed.unwrap();
                assert!(!source.exists());
                assert_eq!(fs::read(&target).unwrap(), b"source");
            }
        }
    }
}
