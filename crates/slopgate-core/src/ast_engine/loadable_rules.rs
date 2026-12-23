//! Remembers which rule sets ast-grep has loaded without an error.
//!
//! A commit check has to notice a rule that ast-grep cannot load, even when that rule
//! does not concern the commit. Whether a set loads depends on the rule files, on
//! ast-grep and on how this program runs it, so a set that loaded completely does not
//! have to be loaded again until one of the three changes (SG-PERF-002). A missing or
//! unwritable record only costs one complete load.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Records are empty files. Rule sets change rarely, so all of them are dropped before
/// their number could matter.
const MAX_RECORDS: usize = 256;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct LoadRecord(PathBuf);

impl LoadRecord {
    /// The record for exactly these rule files, given by their digest, and this ast-grep.
    /// `None` when the executable is a script, which does not say what it runs.
    pub fn new(records: &Path, binary: &Path, rules: &[u8; 32]) -> Option<Self> {
        let binary = binary.canonicalize().ok()?;
        let mut start = [0; 2];
        fs::File::open(&binary)
            .and_then(|mut file| file.read_exact(&mut start))
            .ok()?;
        if start == *b"#!" {
            return None;
        }
        let mut identity = Sha256::new();
        identity.update(rules);
        for program in [binary, std::env::current_exe().ok()?] {
            identity.update(program_identity(&program)?);
        }
        let name: String = identity
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Some(Self(records.join(name)))
    }

    pub fn exists(&self) -> bool {
        self.0.is_file()
    }

    /// Best effort: without a record the next check loads every rule again.
    pub fn write(&self) {
        let Some(records) = self.0.parent() else {
            return;
        };
        let _ = fs::create_dir_all(records);
        if let Ok(entries) = fs::read_dir(records) {
            let old: Vec<_> = entries.flatten().collect();
            if old.len() >= MAX_RECORDS {
                for entry in old {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let _ = fs::write(&self.0, "");
    }
}

/// Differs after an executable was written or replaced. Installers may give every release
/// the same modification time, but on Unix no program can set the time of the last change.
fn program_identity(program: &Path) -> Option<String> {
    let metadata = fs::metadata(program).ok()?;
    #[cfg(unix)]
    let written = {
        use std::os::unix::fs::MetadataExt;
        (metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
    };
    #[cfg(not(unix))]
    let written = (metadata.created().ok()?, metadata.modified().ok()?);
    Some(format!("{program:?} {} {written:?}\n", metadata.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_record_is_only_valid_for_the_same_rules_and_the_same_executable() {
        let directory = TempDir::new().unwrap();
        let records = directory.path().join("records");
        let binary = directory.path().join("ast-grep");
        let record = |rules: u8| LoadRecord::new(&records, &binary, &[rules; 32]);
        assert_eq!(record(1), None);
        fs::write(&binary, "\x7fELF one").unwrap();
        let first = record(1).unwrap();
        assert!(!first.exists());
        first.write();
        assert!(record(1).unwrap().exists());
        assert!(!record(2).unwrap().exists());

        let copy = directory.path().join("other");
        fs::copy(&binary, &copy).unwrap();
        assert_ne!(LoadRecord::new(&records, &copy, &[1; 32]), Some(first));
        fs::write(&binary, "\x7fELF another").unwrap();
        assert!(!record(1).unwrap().exists());
        fs::write(&binary, "#!/bin/sh\n").unwrap();
        assert_eq!(record(1), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_executable_is_noticed_despite_its_old_size_and_modification_time() {
        let directory = TempDir::new().unwrap();
        let binary = directory.path().join("ast-grep");
        fs::write(&binary, "\x7fELF one").unwrap();
        let modified = fs::metadata(&binary).unwrap().modified().unwrap();
        let record = || LoadRecord::new(directory.path(), &binary, &[0; 32]).unwrap();
        let before = record();
        // The file system may round the time of a change to a clock tick.
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(&binary, "\x7fELF two").unwrap();
        let file = fs::File::options().write(true).open(&binary).unwrap();
        file.set_modified(modified).unwrap();
        assert_eq!(fs::metadata(&binary).unwrap().modified().unwrap(), modified);
        assert_ne!(record(), before);
    }

    #[test]
    fn records_do_not_accumulate_and_need_no_writable_directory() {
        let directory = TempDir::new().unwrap();
        let records = directory.path().join("records");
        for index in 0..MAX_RECORDS + 10 {
            LoadRecord(records.join(index.to_string())).write();
        }
        assert_eq!(fs::read_dir(&records).unwrap().count(), 10);
        assert!(LoadRecord(records.join((MAX_RECORDS + 9).to_string())).exists());

        fs::write(directory.path().join("file"), "").unwrap();
        let blocked = LoadRecord(directory.path().join("file/records/one"));
        blocked.write();
        assert!(!blocked.exists());
    }
}
