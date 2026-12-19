use crate::{ans_io, ans_io::Document, encoding::Encoding, mec};
use std::path::Path;

/// MECCA source is always CP437; `encoding` applies to ANSI artwork.
pub fn load(path: &Path, bytes: &[u8], encoding: Encoding) -> Result<Document, String> {
    if mec::matches_path(path) {
        mec::load(bytes)
    } else {
        ans_io::load_auto(bytes, encoding)
    }
}

pub fn save(path: &Path, document: &Document, encoding: Encoding) -> Result<Vec<u8>, String> {
    if mec::matches_path(path) {
        mec::save(document)
    } else {
        ans_io::save(document, encoding)
    }
}
