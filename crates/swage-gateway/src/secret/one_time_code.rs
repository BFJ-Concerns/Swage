//! The codes an authenticator app shows, made from the setup key kept as a
//! `totp_secret` (RFC 6238).
//!
//! What is stored is the key a site gives when an authenticator is set up:
//! its Base32 text, or the whole `otpauth://` address its QR code holds. What
//! a login of this kind gives is the code that holds at the moment it is
//! asked for, and never the key.
//!
//! The site chooses the hash, and all but a few choose SHA-1: it is fixed by
//! the algorithm both sides already agreed on and is no choice of Swage's.

use aws_lc_rs::hmac;
use chrono::{DateTime, Utc};

/// What a site's setup key makes codes with.
pub(super) struct OneTimeCodes {
    key: Vec<u8>,
    algorithm: hmac::Algorithm,
    digits: u32,
    period: u64,
}

impl OneTimeCodes {
    /// Read a setup key as a site gives it. The error says what is wrong with
    /// it and never repeats it.
    pub(super) fn parse(setup: &str) -> Result<Self, String> {
        let setup = setup.trim();
        if !setup.to_ascii_lowercase().starts_with("otpauth:") {
            return Self::with_key(setup);
        }
        let address =
            url::Url::parse(setup).map_err(|_| "the otpauth address cannot be read".to_owned())?;
        if !address
            .host_str()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("totp"))
        {
            return Err("only codes that change with the time can be made".into());
        }
        let parameter = |name: &str| {
            address
                .query_pairs()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.into_owned())
        };
        let mut codes = Self::with_key(
            &parameter("secret").ok_or_else(|| "the otpauth address has no key".to_owned())?,
        )?;
        if let Some(algorithm) = parameter("algorithm") {
            codes.algorithm = match algorithm.to_ascii_uppercase().as_str() {
                "SHA1" => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
                "SHA256" => hmac::HMAC_SHA256,
                "SHA512" => hmac::HMAC_SHA512,
                _ => return Err("the otpauth address names a hash Swage does not know".into()),
            };
        }
        if let Some(digits) = parameter("digits") {
            codes.digits = digits
                .parse()
                .ok()
                .filter(|digits| (6..=8).contains(digits))
                .ok_or_else(|| "a code has 6 to 8 digits".to_owned())?;
        }
        if let Some(period) = parameter("period") {
            codes.period = period
                .parse()
                .ok()
                .filter(|period| (1..=3600).contains(period))
                .ok_or_else(|| "a code lasts between a second and an hour".to_owned())?;
        }
        Ok(codes)
    }

    /// Six digits every thirty seconds, which is what a bare key means.
    fn with_key(base32: &str) -> Result<Self, String> {
        Ok(Self {
            key: decode_base32(base32)?,
            algorithm: hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            digits: 6,
            period: 30,
        })
    }

    /// The code that holds at `moment`.
    pub(super) fn at(&self, moment: DateTime<Utc>) -> String {
        let step = u64::try_from(moment.timestamp()).unwrap_or_default() / self.period;
        let tag = hmac::sign(
            &hmac::Key::new(self.algorithm, &self.key),
            &step.to_be_bytes(),
        );
        let tag = tag.as_ref();
        // RFC 4226, 5.3: the last four bits say which four bytes to take.
        let offset = tag.last().map_or(0, |last| usize::from(last & 0x0f));
        let taken = tag[offset..offset + 4]
            .iter()
            .fold(0_u32, |number, byte| (number << 8) | u32::from(*byte))
            & 0x7fff_ffff;
        let code = u64::from(taken) % 10_u64.pow(self.digits);
        format!("{code:0width$}", width = self.digits as usize)
    }

    /// How long after `moment` the code that holds then goes on holding.
    pub(super) fn left_at(&self, moment: DateTime<Utc>) -> std::time::Duration {
        let seconds = u64::try_from(moment.timestamp()).unwrap_or_default();
        std::time::Duration::from_secs(self.period - seconds % self.period)
    }
}

/// The bytes of a Base32 key, written with spaces, dashes or padding or not,
/// in either case.
fn decode_base32(text: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(text.len() * 5 / 8);
    let (mut held, mut bits, mut length) = (0_u32, 0_u32, 0_usize);
    for character in text
        .chars()
        .filter(|character| !character.is_whitespace() && !matches!(character, '-' | '='))
    {
        let value = match character.to_ascii_uppercase() {
            letter @ 'A'..='Z' => letter as u32 - 'A' as u32,
            digit @ '2'..='7' => digit as u32 - '2' as u32 + 26,
            _ => {
                return Err(
                    "a setup key is made of the letters A to Z and the digits 2 to 7".into(),
                );
            }
        };
        held = (held << 5) | value;
        bits += 5;
        length += 1;
        if bits >= 8 {
            bits -= 8;
            bytes.push((held >> bits) as u8);
            held &= (1 << bits) - 1;
        }
    }
    if length < 16 {
        return Err("a setup key has at least 16 letters and digits".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(codes: &OneTimeCodes, seconds: i64) -> String {
        codes.at(DateTime::from_timestamp(seconds, 0).unwrap())
    }

    /// The test vectors of RFC 6238, Appendix B.
    #[test]
    fn the_codes_are_the_standards() {
        for (algorithm, key, codes) in [
            (
                "SHA1",
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
                ["94287082", "07081804", "65353130"],
            ),
            (
                "SHA256",
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZA",
                ["46119246", "68084774", "77737706"],
            ),
            (
                "SHA512",
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNA",
                ["90693936", "25091201", "47863826"],
            ),
        ] {
            let made = OneTimeCodes::parse(&format!(
                "otpauth://totp/Example:me?secret={key}&algorithm={algorithm}&digits=8"
            ))
            .unwrap();
            for (seconds, code) in [59, 1_111_111_109, 20_000_000_000].into_iter().zip(codes) {
                assert_eq!(at(&made, seconds), code, "{algorithm} at {seconds}");
            }
        }
    }

    #[test]
    fn a_code_holds_until_the_next_begins() {
        let codes = OneTimeCodes::parse(
            "otpauth://totp/Example:me?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&period=3600",
        )
        .unwrap();
        let given = 3600 * 5 + 60;
        let left = codes.left_at(DateTime::from_timestamp(given, 0).unwrap());
        assert_eq!(left.as_secs(), 3600 - 60);
        let changes = given + i64::try_from(left.as_secs()).unwrap();
        assert_eq!(at(&codes, changes - 1), at(&codes, given));
        assert_ne!(at(&codes, changes), at(&codes, given));
    }

    #[test]
    fn a_bare_key_is_read_however_the_site_writes_it() {
        for key in [
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
            " gezd gnbv gy3t qojq gezd gnbv gy3t qojq ",
            "GEZD-GNBV-GY3T-QOJQ-GEZD-GNBV-GY3T-QOJQ====",
        ] {
            assert_eq!(at(&OneTimeCodes::parse(key).unwrap(), 59), "287082");
        }
    }

    #[test]
    fn what_cannot_make_a_code_is_refused_without_being_repeated() {
        for setup in [
            "short",
            "NOT-A-KEY-0189-0189-0189",
            "otpauth://hotp/me?secret=GEZDGNBVGY3TQOJQ&counter=1",
            "otpauth://totp/me",
            "otpauth://totp/me?secret=GEZDGNBVGY3TQOJQ&digits=40",
            "otpauth://totp/me?secret=GEZDGNBVGY3TQOJQ&period=0",
        ] {
            let Err(refusal) = OneTimeCodes::parse(setup) else {
                panic!("{setup} makes codes");
            };
            assert!(!refusal.contains(setup), "{refusal}");
        }
    }
}
