//! Remembers which rule sets ast-grep has loaded without an error.
//!
//! A commit check has to notice a rule that ast-grep cannot load, even when that rule
//! does not concern the commit. Loading is a function of the rule files and of
//! ast-grep itself, so a set that loaded completely does not have to be loaded again
//! until one of them changes. A lost or unwritable record only costs one complete load.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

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
        let mut file = fs::File::open(&binary).ok()?;
        file.read_exact(&mut start).ok()?;
        if start == *b"#!" {
            return None;
        }
        let metadata = file.metadata().ok()?;
        let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        let mut identity = Sha256::new();
        identity.update(rules);
        identity.update(metadata.len().to_le_bytes());
        identity.update(modified.as_nanos().to_le_bytes());
        identity.update(binary.as_os_str().as_encoded_bytes());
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
