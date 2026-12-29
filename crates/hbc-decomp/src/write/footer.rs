// Hermes bytecode file footer: SHA-1 over all bytes preceding the footer.
//
// The footer arrived with HBC 75. Older images simply end after their debug info
// (compiler output for v60 to v74 carries no trailing hash), so there is nothing
// to verify and the last 20 bytes are content that must not be overwritten.

use crate::error::Result;
use sha1::{Digest, Sha1};

use super::header_write::MAGIC;

pub const FOOTER_LEN: usize = 20;
// First bytecode version whose files end with a SHA-1 footer.
pub const FOOTER_MIN_VERSION: u32 = 75;

// The version field, when `buf` starts like a Hermes image.
fn image_version(buf: &[u8]) -> Option<u32> {
    let version = buf.get(8..12)?;
    (buf[..8] == MAGIC.to_le_bytes())
        .then(|| u32::from_le_bytes([version[0], version[1], version[2], version[3]]))
}

// Length of the footer the image in `buf` is expected to end with.
pub fn footer_len(buf: &[u8]) -> usize {
    match image_version(buf) {
        Some(version) if version < FOOTER_MIN_VERSION => 0,
        _ => FOOTER_LEN,
    }
}

// Compute the footer hash for `bytes_without_footer` (entire image except the
// trailing hash itself).
pub fn compute_file_hash(bytes_without_footer: &[u8]) -> Result<[u8; FOOTER_LEN]> {
    let digest = Sha1::digest(bytes_without_footer);
    let mut out = [0u8; FOOTER_LEN];
    out.copy_from_slice(&digest);
    Ok(out)
}

// Append the footer to a fully laid-out buffer (headers + sections, no hash).
// Does nothing for versions that have no footer.
pub fn append_footer(buf: &mut Vec<u8>) -> Result<()> {
    if footer_len(buf) == 0 {
        return Ok(());
    }
    let hash = compute_file_hash(buf)?;
    buf.extend_from_slice(&hash);
    Ok(())
}

// Recompute and replace the trailing 20-byte SHA-1 footer in place.
// If `buf` is shorter than 20 bytes, append a new footer. Does nothing for
// versions that have no footer.
pub fn rehash_footer(buf: &mut Vec<u8>) -> Result<()> {
    let footer = footer_len(buf);
    if footer == 0 {
        return Ok(());
    }
    if buf.len() >= footer {
        buf.truncate(buf.len() - footer);
    }
    append_footer(buf)
}

// True when the image is intact as far as its version lets us tell: the last 20
// bytes equal the SHA-1 of the prefix, or, before footers existed, the header's
// file length matches.
pub fn verify_footer(buf: &[u8]) -> bool {
    if footer_len(buf) == 0 {
        return buf
            .get(32..36)
            .is_some_and(|len| len == (buf.len() as u32).to_le_bytes().as_slice());
    }
    if buf.len() < FOOTER_LEN {
        return false;
    }
    let (body, foot) = buf.split_at(buf.len() - FOOTER_LEN);
    match compute_file_hash(body) {
        Ok(h) => h.as_slice() == foot,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::testdata;

    // Genuine compiler output from before the footer existed.
    #[test]
    fn hbc74_has_no_footer_to_verify_or_rewrite() {
        let bytes = testdata::patch_v74();
        assert_eq!(footer_len(&bytes), 0);
        assert!(verify_footer(&bytes));

        let mut rehashed = bytes.clone();
        rehash_footer(&mut rehashed).unwrap();
        append_footer(&mut rehashed).unwrap();
        assert_eq!(rehashed, bytes, "a v74 image must not gain or lose bytes");

        assert!(!verify_footer(&bytes[..bytes.len() - 1]), "truncated file");
    }

    #[test]
    fn footer_starts_at_version_75() {
        let mut image = vec![0u8; 128];
        image[..8].copy_from_slice(&MAGIC.to_le_bytes());
        image[8..12].copy_from_slice(&74u32.to_le_bytes());
        assert_eq!(footer_len(&image), 0);
        image[8..12].copy_from_slice(&75u32.to_le_bytes());
        assert_eq!(footer_len(&image), FOOTER_LEN);
        append_footer(&mut image).unwrap();
        assert!(verify_footer(&image));
        image[40] ^= 1;
        assert!(!verify_footer(&image));
    }

    #[test]
    fn footer_matches_real_fixtures() {
        for rel in [
            "../../examples/react-native/v96/expressions/generator/bytecode.hbc",
            "../../examples/react-native/v98/expressions/generator/bytecode.hbc",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            if !crate::write::corpus_fixture_present(&path.to_string_lossy()) {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                verify_footer(&bytes),
                "footer mismatch for {}",
                path.display()
            );
            let mut clone = bytes.clone();
            rehash_footer(&mut clone).unwrap();
            assert_eq!(
                clone,
                bytes,
                "rehash changed identity for {}",
                path.display()
            );
        }
    }
}
