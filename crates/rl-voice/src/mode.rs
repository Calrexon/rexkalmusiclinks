//! Transport encryption mode selection ([D]).

pub const AES_GCM: &str = "aead_aes256_gcm_rtpsize";
pub const XCHACHA: &str = "aead_xchacha20_poly1305_rtpsize";

/// Picks a mode from the `modes` list in Ready: AES-GCM if present (hardware accelerated),
/// otherwise XChaCha20 (Discord always offers it). `None` if neither is offered.
pub fn select(modes: &[String]) -> Option<&'static str> {
    [AES_GCM, XCHACHA]
        .into_iter()
        .find(|k| modes.iter().any(|m| m == k))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn aes_first() {
        assert_eq!(select(&v(&[XCHACHA, AES_GCM])), Some(AES_GCM));
        assert_eq!(select(&v(&[XCHACHA, "xsalsa20_poly1305"])), Some(XCHACHA));
        assert_eq!(select(&v(&["xsalsa20_poly1305"])), None);
    }
}
