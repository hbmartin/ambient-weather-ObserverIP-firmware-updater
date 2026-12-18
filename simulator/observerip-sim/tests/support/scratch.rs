use std::fs::{self, DirBuilder};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A directory for one test's files. It is removed when dropped, unless the
/// test is failing: then it stays, for its files to show what went wrong.
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    /// Makes the directory and prints its path, which libtest captures and
    /// shows only in a failing test's report. The path is printed here, not
    /// when a failing test drops the directory: a print that fails while the
    /// test unwinds would abort the whole test binary.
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
                Ok(()) => {
                    eprintln!(
                        "scratch directory {} (kept if the test fails)",
                        path.display()
                    );
                    return Self(path);
                }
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
    /// Removes the directory, unless a test is failing. It prints nothing:
    /// [`ScratchDir::new`] already printed the path.
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
