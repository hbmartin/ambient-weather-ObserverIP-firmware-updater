use std::fs::{self, DirBuilder};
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
            // eprintln!, not a write to stderr itself: libtest captures what
            // the macro prints, into a buffer that cannot fail, and shows it in
            // the failing test's report. A direct write skips the capture.
            eprintln!("kept {} for the failing test", self.0.display());
            return;
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}
