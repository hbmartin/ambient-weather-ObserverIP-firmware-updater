use std::fs::{self, DirBuilder};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct ScratchDir(PathBuf);

impl ScratchDir {
    pub fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        loop {
            let path = std::env::temp_dir().join(format!(
                "observerip-sim-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match builder.create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("creating {}: {error}", path.display()),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    /// Removes the directory, unless a test is failing: then it stays, for
    /// its files to show what went wrong, and its path is printed.
    fn drop(&mut self) {
        if std::thread::panicking() {
            // eprintln! panics if stderr fails, which would abort the test
            // binary during the unwind: a lost note is better.
            let _ = writeln!(
                std::io::stderr().lock(),
                "kept {} for the failing test",
                self.0.display()
            );
            return;
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}
