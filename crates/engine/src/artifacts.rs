use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use plugah_domain::MAX_DOCUMENT_BYTES;
use serde_json::Value;
use tempfile::NamedTempFile;
use uuid::Uuid;

#[derive(Clone)]
pub struct Artifacts(PathBuf);

impl Artifacts {
    pub fn open(state: &Path) -> Result<Self> {
        let path = state.join("artifacts");
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    pub fn write(&self, attempt: &str, value: &Value) -> Result<String> {
        let id = Uuid::parse_str(attempt)?.to_string();
        let bytes = serde_json::to_vec(value)?;
        ensure!(
            bytes.len() <= MAX_DOCUMENT_BYTES,
            "artifact exceeds size limit"
        );
        let mut file = NamedTempFile::new_in(&self.0)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(self.0.join(format!("{id}.json")))?;
        File::open(&self.0)?.sync_all()?;
        Ok(id)
    }

    pub fn read(&self, id: &str) -> Result<Value> {
        let id = Uuid::parse_str(id)?.to_string();
        let file = File::open(self.0.join(format!("{id}.json"))).context("open artifact")?;
        let mut bytes = Vec::new();
        file.take(MAX_DOCUMENT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_DOCUMENT_BYTES,
            "artifact exceeds size limit"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(crate) fn collect(&self, keep: &std::collections::HashSet<String>) -> Result<usize> {
        let mut removed = 0;
        for entry in fs::read_dir(&self.0)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let orphan = name
                .strip_suffix(".json")
                .is_some_and(|id| Uuid::parse_str(id).is_ok() && !keep.contains(id));
            if entry.file_type()?.is_file() && (orphan || name.starts_with(".tmp")) {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}
