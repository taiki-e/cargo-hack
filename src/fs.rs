// SPDX-License-Identifier: Apache-2.0 OR MIT

use std::path::Path;

use anyhow::{Context as _, Result};

/// A wrapper for [`std::fs::write`].
pub(crate) fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<()> {
    fn inner(path: &Path, contents: &[u8]) -> Result<()> {
        #[allow(clippy::disallowed_methods)] // we are crate::fs
        let res = std::fs::write(path, contents);
        res.with_context(|| format!("failed to write to file `{}`", path.display()))
    }
    inner(path.as_ref(), contents.as_ref())
}

/// A wrapper for [`std::fs::read`].
pub(crate) fn read(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    fn inner(path: &Path) -> Result<Vec<u8>> {
        #[allow(clippy::disallowed_methods)] // we are crate::fs
        let res = std::fs::read(path);
        res.with_context(|| format!("failed to read from file `{}`", path.display()))
    }
    inner(path.as_ref())
}

/// A wrapper for [`std::fs::read_to_string`].
pub(crate) fn read_to_string(path: impl AsRef<Path>) -> Result<String> {
    fn inner(path: &Path) -> Result<String> {
        #[allow(clippy::disallowed_methods)] // we are crate::fs
        let res = std::fs::read_to_string(path);
        res.with_context(|| format!("failed to read from file `{}`", path.display()))
    }
    inner(path.as_ref())
}
