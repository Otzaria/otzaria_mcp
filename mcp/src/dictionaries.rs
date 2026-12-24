//! The word lists of the app's advanced search: its files on disk, else copies built in.
//! To refresh a copy: `git show origin/dev:assets/NAME | zstd -19 -o NAME.zst` in the app's
//! repository, into `mcp/assets`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::de::IgnoredAny;

pub(crate) struct Dictionary {
    file: Option<PathBuf>,
    built_in: &'static [u8],
}

impl Dictionary {
    /// Aramaic translations.
    pub(crate) fn translations(dir: Option<&Path>) -> Dictionary {
        let built_in = include_bytes!("../assets/dictionary.json.zst");
        Dictionary::find(dir, &["dictionary.json"], built_in)
    }

    /// Acronyms: the list the app searches with, before that of its dictionary tool.
    pub(crate) fn acronyms(dir: Option<&Path>) -> Dictionary {
        let built_in = include_bytes!("../assets/search_acronyms.json.zst");
        Dictionary::find(dir, &["search_acronyms.json", "Acronyms.json"], built_in)
    }

    fn find(dir: Option<&Path>, names: &[&str], built_in: &'static [u8]) -> Dictionary {
        let on_disk = dir.and_then(|dir| {
            let mut files = names.iter().map(|name| dir.join(name));
            files.find(|file| file.is_file())
        });
        let file = on_disk.filter(|file| {
            check(file)
                .map_err(|e| eprintln!("otzaria-mcp: cannot read {}: {e:#}", file.display()))
                .is_ok()
        });
        Dictionary { file, built_in }
    }

    /// The path of the file, or `built-in`.
    pub(crate) fn source(&self) -> String {
        self.file.as_ref().map_or_else(
            || "built-in".to_string(),
            |file| file.to_string_lossy().into_owned(),
        )
    }

    pub(crate) fn json(&self) -> Vec<u8> {
        let file = self.file.as_ref().and_then(|file| std::fs::read(file).ok());
        file.unwrap_or_else(|| {
            zstd::decode_all(self.built_in).expect("the built-in dictionary is a zstd frame")
        })
    }
}

/// Fail unless `file` holds a JSON object, as both lists are.
fn check(file: &Path) -> Result<()> {
    serde_json::from_slice::<HashMap<String, IgnoredAny>>(&std::fs::read(file)?)?;
    Ok(())
}
