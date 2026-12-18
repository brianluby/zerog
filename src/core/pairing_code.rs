//! Short authentication string (SAS) for pairing confirmation.
//!
//! Trust-on-first-use cannot tell a real peer from a man in the middle. The
//! pairing code gives the two humans something to compare out of band: it is
//! derived from *both* certificates, so a relay sitting between the peers
//! produces a different code on each side and the comparison fails.

use crate::quic::Fingerprint;
use sha2::{Digest, Sha256};

/// Domain separator so this hash cannot be confused with a fingerprint.
const PAIRING_CODE_CONTEXT: &[u8] = b"zerog-pairing-code-v1";

/// Number of decimal digits in a pairing code.
pub const PAIRING_CODE_DIGITS: usize = 6;

/// The six-digit code shown on both screens for a pairing attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode(pub String);

/// Derives the shared pairing code from the two certificate fingerprints.
///
/// The fingerprints are ordered before hashing, so both peers compute the same
/// code no matter which of them is the client. The result is always
/// [`PAIRING_CODE_DIGITS`] digits, zero padded.
pub fn derive_pairing_code(
    local_fingerprint: &Fingerprint,
    remote_fingerprint: &Fingerprint,
) -> PairingCode {
    let (lower, upper) = if local_fingerprint.0 <= remote_fingerprint.0 {
        (local_fingerprint.0, remote_fingerprint.0)
    } else {
        (remote_fingerprint.0, local_fingerprint.0)
    };

    let mut hasher = Sha256::new();
    hasher.update(PAIRING_CODE_CONTEXT);
    hasher.update(lower);
    hasher.update(upper);
    let digest = hasher.finalize();

    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    let modulus = 10u64.pow(PAIRING_CODE_DIGITS as u32);
    let value = u64::from_be_bytes(bytes) % modulus;

    PairingCode(format!("{:0width$}", value, width = PAIRING_CODE_DIGITS))
}

/// The pairing code when the local fingerprint is available; `None` until the
/// local certificate exists.
pub fn pairing_code_if_available(
    local_fingerprint: Option<&Fingerprint>,
    remote_fingerprint: &Fingerprint,
) -> Option<PairingCode> {
    local_fingerprint.map(|local| derive_pairing_code(local, remote_fingerprint))
}

/// A well-formed code is exactly six ASCII digits.
pub fn code_is_well_formed(code: &PairingCode) -> bool {
    code.0.len() == PAIRING_CODE_DIGITS && code.0.chars().all(|c| c.is_ascii_digit())
}

/// Display form `"{first3} {last3}"`; a malformed code displays as empty,
/// which hides the code block while the dialog stays decidable.
pub fn code_for_display(code: &PairingCode) -> String {
    if code_is_well_formed(code) {
        format!("{} {}", &code.0[..3], &code.0[3..])
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint(seed: u8) -> Fingerprint {
        Fingerprint([seed; 32])
    }

    #[test]
    fn code_is_independent_of_argument_order() {
        let a = fingerprint(1);
        let b = fingerprint(2);
        assert_eq!(derive_pairing_code(&a, &b), derive_pairing_code(&b, &a));
    }

    #[test]
    fn code_is_six_digits() {
        let code = derive_pairing_code(&fingerprint(7), &fingerprint(9));
        assert_eq!(code.0.len(), PAIRING_CODE_DIGITS);
        assert!(code.0.chars().all(|c| c.is_ascii_digit()), "code: {}", code.0);
    }

    #[test]
    fn different_peers_produce_different_codes() {
        let local = fingerprint(1);
        assert_ne!(
            derive_pairing_code(&local, &fingerprint(2)),
            derive_pairing_code(&local, &fingerprint(3)),
            "a different remote certificate must change the code"
        );
    }

    #[test]
    fn code_is_stable_for_the_same_pair() {
        let a = fingerprint(0xAB);
        let b = fingerprint(0xCD);
        assert_eq!(derive_pairing_code(&a, &b), derive_pairing_code(&a, &b));
    }

    #[test]
    fn code_derives_from_the_context_label() {
        // Guards against silently dropping the domain separator, which would
        // turn this into a bare fingerprint comparison.
        let mut hasher = Sha256::new();
        hasher.update(PAIRING_CODE_CONTEXT);
        hasher.update(fingerprint(1).0);
        hasher.update(fingerprint(2).0);
        let digest = hasher.finalize();
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&digest[..8]);
        let expected = PairingCode(format!("{:06}", u64::from_be_bytes(bytes) % 1_000_000));
        assert_eq!(derive_pairing_code(&fingerprint(1), &fingerprint(2)), expected);
    }

    #[test]
    fn code_is_absent_without_a_local_fingerprint() {
        let remote = fingerprint(2);
        assert_eq!(pairing_code_if_available(None, &remote), None);
        assert_eq!(
            pairing_code_if_available(Some(&fingerprint(1)), &remote),
            Some(derive_pairing_code(&fingerprint(1), &remote))
        );
    }

    #[test]
    fn display_form_groups_digits_and_hides_malformed_codes() {
        assert_eq!(code_for_display(&PairingCode("123456".to_string())), "123 456");
        assert_eq!(code_for_display(&PairingCode("000042".to_string())), "000 042");
        assert!(code_is_well_formed(&PairingCode("123456".to_string())));
        for malformed in ["12345", "1234567", "12 3456", "abcdef", ""] {
            let code = PairingCode(malformed.to_string());
            assert!(!code_is_well_formed(&code), "code: {malformed}");
            assert_eq!(code_for_display(&code), "", "code: {malformed}");
        }
    }
}
