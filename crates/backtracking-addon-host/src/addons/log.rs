//! What an add-on prints, kept in a file for whoever makes it.
//!
//! The program gets the file itself as its output. Printing never waits for the host, and what a
//! program says as it crashes is not lost. The host adds lines of its own about the run.

use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use backtracking_core::LocalTime;

use super::files;

const FOLDER: &str = "addon-logs";
/// A log that gets longer starts over. This much of it stays in the older file.
const LIMIT: u64 = 1024 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct Log {
    folder: PathBuf,
    path: PathBuf,
    older_name: String,
    file: File,
    /// How long the file would be if the add-on had printed nothing.
    own: u64,
    printed: bool,
    checked: Instant,
}

impl Log {
    /// The log for one run. The `first` run since the app started begins a new file, and what
    /// was there becomes the older one.
    pub(super) fn open(root: &Path, id: &str, first: bool) -> io::Result<Self> {
        let folder = root.join(FOLDER);
        files::private_dir(&folder)?;
        let [name, older_name] = names(id);
        let path = folder.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if files::is_link(&metadata) => {
                return Err(io::Error::other("the log is a link to another place"));
            }
            // Where a program keeps the file from being renamed, it goes on in it.
            Ok(_) if first => drop(fs::rename(&path, folder.join(&older_name))),
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let file = files::append_private(&path)?;
        let own = file.metadata()?.len();
        Ok(Self {
            folder,
            path,
            older_name,
            file,
            own,
            printed: false,
            checked: Instant::now(),
        })
    }

    /// The end of the file, wherever that is when something is written.
    pub(super) fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn path(&self) -> Option<&str> {
        self.path.to_str()
    }

    /// Adds a line of the host.
    pub(super) fn note(&mut self, text: impl Display) {
        // A message quoted from the add-on can be long, and hold anything.
        let text: String = text.to_string().chars().take(1000).collect();
        let text = text.replace(char::is_control, " ");
        let break_line = if self.ends_within_a_line() { "\n" } else { "" };
        let line = format!("{break_line}--- {} {text}\n", LocalTime::now());
        if self.file.write_all(line.as_bytes()).is_ok() {
            self.own += line.len() as u64;
        }
    }

    fn ends_within_a_line(&self) -> bool {
        let last = || -> io::Result<u8> {
            // On its own, so that nothing moves in the file that the program prints to.
            let mut file = File::open(&self.path)?;
            file.seek(SeekFrom::End(-1))?;
            let mut byte = [0];
            file.read_exact(&mut byte)?;
            Ok(byte[0])
        };
        last().is_ok_and(|byte| byte != b'\n')
    }

    /// Whether the add-on has printed anything in this run. It looks once in a while, and also
    /// keeps the log from getting too long then.
    pub(super) fn poll(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.checked) >= CHECK_INTERVAL {
            self.checked = now;
            self.check();
        }
        self.printed
    }

    /// [`Log::poll`] without waiting for its time, for the end of a run.
    pub(super) fn check(&mut self) -> bool {
        if let Ok(metadata) = self.file.metadata() {
            let length = metadata.len();
            self.printed |= length > self.own;
            if length > LIMIT && self.start_over(length).is_ok() {
                self.own = 0;
                self.note(format!("Older lines are in {}", self.older_name));
            }
        }
        self.printed
    }

    /// The program prints on into the same file. What it prints between the two steps is lost.
    fn start_over(&self, length: u64) -> backtracking_addon::Result<()> {
        let mut log = OpenOptions::new().read(true).write(true).open(&self.path)?;
        log.seek(SeekFrom::Start(length - LIMIT))?;
        let mut newest = Vec::new();
        (&log).take(LIMIT).read_to_end(&mut newest)?;
        files::replace(&self.folder, &self.older_name, &newest)?;
        Ok(log.set_len(0)?)
    }
}

/// Deletes the logs of an add-on that is removed. One that is open in a program can stay.
pub(super) fn remove(root: &Path, id: &str) {
    for name in names(id) {
        let _ = fs::remove_file(root.join(FOLDER).join(name));
    }
}

/// The current file and the older one. An id has no underscore, so no two add-ons share a name.
fn names(id: &str) -> [String; 2] {
    [format!("{id}.log"), format!("{id}_old.log")]
}

#[cfg(test)]
mod tests {
    use super::super::testing::{TestDir, link, log_lines};
    use super::*;

    const ID: &str = "com.example.test";

    fn read(root: &Path, name: &str) -> String {
        fs::read_to_string(root.join(FOLDER).join(name)).unwrap()
    }

    fn lines(root: &Path, name: &str) -> Vec<String> {
        log_lines(&root.join(FOLDER).join(name))
    }

    /// The program's own way to the file.
    fn print(log: &Log, text: &str) {
        log.file()
            .try_clone()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn a_log_tells_what_the_host_knows_from_what_the_addon_printed() {
        let dir = TestDir::new();
        let mut log = Log::open(&dir.0, ID, true).unwrap();
        log.note("Started");
        assert!(!log.check());
        print(&log, "Listening\nHalf a li");
        assert!(log.check());
        log.note("It said \"a\r\nb\"");
        assert_eq!(
            lines(&dir.0, "com.example.test.log"),
            [
                "--- Started",
                "Listening",
                "Half a li",
                "--- It said \"a  b\""
            ]
        );
        assert!(log.path().unwrap().ends_with("com.example.test.log"));

        // Another run in the same session goes on in the file, and has printed nothing yet.
        let mut again = Log::open(&dir.0, ID, false).unwrap();
        again.note("Started again");
        assert!(!again.check());
        assert_eq!(lines(&dir.0, "com.example.test.log").len(), 5);
        drop((log, again));

        // The next session begins a new one and keeps the last.
        let mut next = Log::open(&dir.0, ID, true).unwrap();
        next.note("Started in the next session");
        assert_eq!(
            lines(&dir.0, "com.example.test.log"),
            ["--- Started in the next session"]
        );
        assert_eq!(lines(&dir.0, "com.example.test_old.log").len(), 5);
        drop(next);

        remove(&dir.0, ID);
        assert_eq!(fs::read_dir(dir.0.join(FOLDER)).unwrap().count(), 0);
    }

    #[test]
    fn a_long_log_starts_over_and_keeps_its_newest_lines() {
        let dir = TestDir::new();
        let mut log = Log::open(&dir.0, ID, true).unwrap();
        let line = "x".repeat(1023) + "\n";
        print(&log, "The first line\n");
        print(&log, &line.repeat(1023));
        // Not longer than the limit yet. The size is looked at once in a second.
        assert!(!log.poll(log.checked));
        assert!(log.poll(log.checked + CHECK_INTERVAL));
        assert_eq!(read(&dir.0, "com.example.test.log").len(), 15 + 1023 * 1024);
        print(&log, &line.repeat(2));
        print(&log, "The last line\n");
        log.check();
        assert_eq!(
            lines(&dir.0, "com.example.test.log"),
            ["--- Older lines are in com.example.test_old.log"]
        );
        let older = read(&dir.0, "com.example.test_old.log");
        assert_eq!(older.len() as u64, LIMIT);
        assert!(!older.contains("The first line") && older.ends_with("The last line\n"));
        // The program still has its way to the file, which is now short.
        print(&log, "Going on\n");
        assert!(read(&dir.0, "com.example.test.log").ends_with("Going on\n"));
        assert!(read(&dir.0, "com.example.test.log").len() < 200);
    }

    #[test]
    fn a_log_is_not_written_through_a_link() {
        let dir = TestDir::new();
        let other = dir.0.join("other");
        fs::create_dir_all(dir.0.join(FOLDER)).unwrap();
        fs::create_dir(&other).unwrap();
        link(&dir.0.join(FOLDER).join("com.example.test.log"), &other);
        for first in [true, false] {
            assert!(Log::open(&dir.0, ID, first).is_err());
        }
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
    }
}
