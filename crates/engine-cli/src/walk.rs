//! File-system walk scheduler shared by the sample CLI and its P06 comparison.
//! The iterator order from read_dir is never treated as a sorted file order.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, ReadDir};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const EXCLUDED_DIRECTORIES: [&str; 3] = [".git", "target", "node_modules"];

#[derive(Debug, Clone, Copy)]
pub(crate) struct WalkOptions {
    pub quantum_entries: usize,
    pub max_open_directories: usize,
}

impl WalkOptions {
    #[allow(dead_code)] // The full-directory mode is used by the comparison bench.
    pub const fn full_directory() -> Self {
        Self {
            quantum_entries: usize::MAX,
            max_open_directories: 1,
        }
    }

    pub const fn round_robin() -> Self {
        Self {
            quantum_entries: 64,
            max_open_directories: 16,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WalkStats {
    pub skipped_unreadable: usize,
    pub cancelled: bool,
    pub visited_files: usize,
    pub peak_open_directories: usize,
    pub enumerate_elapsed: Duration,
    pub visit_elapsed: Duration,
}

pub(crate) fn walk_files(
    root: &Path,
    options: WalkOptions,
    mut should_stop: impl FnMut() -> bool,
    mut on_discovered: impl FnMut(&Path),
    mut visit: impl FnMut(PathBuf) -> bool,
) -> io::Result<WalkStats> {
    assert!(options.quantum_entries > 0 && options.max_open_directories > 0);
    let started = Instant::now();
    let mut stats = WalkStats::default();
    let mut unopened = VecDeque::from([root.to_owned()]);
    let mut active = VecDeque::<ReadDir>::new();
    let mut open_count = 0;

    while !unopened.is_empty() || !active.is_empty() {
        if should_stop() {
            stats.cancelled = true;
            finish(&mut stats, started);
            return Ok(stats);
        }
        let mut entries = if open_count < options.max_open_directories {
            if let Some(directory) = unopened.pop_front() {
                match fs::read_dir(&directory) {
                    Ok(entries) => {
                        open_count += 1;
                        stats.peak_open_directories = stats.peak_open_directories.max(open_count);
                        entries
                    }
                    Err(error) if directory == root => return Err(error),
                    Err(_) => {
                        stats.skipped_unreadable += 1;
                        continue;
                    }
                }
            } else {
                active.pop_front().expect("an active directory remains")
            }
        } else {
            active
                .pop_front()
                .expect("the handle cap has an active iterator")
        };

        let mut exhausted = false;
        for _ in 0..options.quantum_entries {
            if should_stop() {
                stats.cancelled = true;
                finish(&mut stats, started);
                return Ok(stats);
            }
            let Some(entry) = entries.next() else {
                exhausted = true;
                break;
            };
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    stats.skipped_unreadable += 1;
                    continue;
                }
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    stats.skipped_unreadable += 1;
                    continue;
                }
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if !EXCLUDED_DIRECTORIES
                    .iter()
                    .any(|excluded| entry.file_name() == OsStr::new(excluded))
                {
                    unopened.push_back(entry.path());
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(root)
                .expect("read_dir entries remain below the search root")
                .to_owned();
            on_discovered(&relative);
            let visit_started = Instant::now();
            let keep_walking = visit(relative);
            stats.visit_elapsed += visit_started.elapsed();
            stats.visited_files += 1;
            if !keep_walking {
                stats.cancelled = true;
                finish(&mut stats, started);
                return Ok(stats);
            }
        }
        if exhausted {
            open_count -= 1;
        } else {
            active.push_back(entries);
        }
    }

    finish(&mut stats, started);
    Ok(stats)
}

fn finish(stats: &mut WalkStats, started: Instant) {
    stats.enumerate_elapsed = started.elapsed().saturating_sub(stats.visit_elapsed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn many_large_directories_keep_the_handle_limit_and_visit_every_file() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("kasane-walk-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).expect("fixture root");
        for directory in 0..20 {
            let path = root.join(format!("directory-{directory:02}"));
            fs::create_dir(&path).expect("fixture directory");
            for file in 0..70 {
                fs::write(path.join(format!("file-{file:02}.txt")), []).expect("fixture file");
            }
        }
        let stats = walk_files(
            &root,
            WalkOptions::round_robin(),
            || false,
            |_| {},
            |_| true,
        )
        .expect("walk");
        assert_eq!(stats.visited_files, 20 * 70);
        assert_eq!(stats.skipped_unreadable, 0);
        assert!(!stats.cancelled);
        assert_eq!(stats.peak_open_directories, 16);
        fs::remove_dir_all(root).expect("remove fixture");
    }
}
