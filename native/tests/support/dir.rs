use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Owns a private test directory until the fixture goes out of scope.
pub(super) struct Dir(pub(super) PathBuf);

impl Dir {
    pub(super) fn reserve(tag: &str, max_path_bytes: Option<usize>) -> Self {
        let parent = std::env::temp_dir();
        for attempt in 0..100 {
            let name = format!("fzk-{tag}-{}-{attempt}", std::process::id());
            let mut path = parent.join(&name);
            if let Some(limit) = max_path_bytes
                && path.as_os_str().len() > limit
            {
                path = Path::new("/tmp").join(name);
                assert!(path.as_os_str().len() <= limit, "fixture path too long");
            }
            // A collision belongs to someone else. Only a successful mkdir arms cleanup.
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create fixture {}: {error}", path.display()),
            }
        }
        panic!("could not reserve a unique fixture directory for {tag}");
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn check_fixture_collision(create: impl Fn() -> Dir) {
    let first = create();
    let marker = first.0.join("marker");
    fs::write(&marker, "original").unwrap();
    let second = create();
    let second_path = second.0.clone();
    drop(second);
    assert_eq!(fs::read_to_string(marker).unwrap(), "original");
    assert!(!second_path.exists());
    assert_eq!(
        fs::metadata(&first.0).unwrap().permissions().mode() & 0o777,
        0o700
    );
}
