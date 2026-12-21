//! Phone number normalization, so that one number is always one contact.

/// Converts a phone number to E.164 ("+639171234567"). Numbers without a
/// country code are taken as Philippine. None if it is not a full phone number,
/// e.g. a short code or an alphanumeric sender ID.
pub fn normalize(input: &str) -> Option<String> {
    let compact: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && !"-().".contains(*c))
        .collect();
    let (international, digits) = match compact.strip_prefix('+') {
        Some(rest) => (true, rest),
        None => (false, compact.as_str()),
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if international {
        return ((8..=15).contains(&digits.len()) && !digits.starts_with('0'))
            .then(|| format!("+{digits}"));
    }
    match (digits.as_bytes().first()?, digits.len()) {
        (b'0', 10..=11) => Some(format!("+63{}", &digits[1..])),
        (b'9', 10) => Some(format!("+63{digits}")),
        (b'6', 12) if digits.starts_with("63") => Some(format!("+{digits}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_formats_become_e164() {
        for input in [
            "+639171234567",
            "0917-123-4567",
            " (0917) 123 4567 ",
            "639171234567",
            "9171234567",
            "+63 917.123.4567",
        ] {
            assert_eq!(
                normalize(input).as_deref(),
                Some("+639171234567"),
                "{input}"
            );
        }
        assert_eq!(normalize("0281234567").as_deref(), Some("+63281234567"));
        assert_eq!(normalize("+14155550123").as_deref(), Some("+14155550123"));
    }

    #[test]
    fn everything_else_is_rejected() {
        for input in [
            "",
            "+",
            "8080",
            "GLOBE",
            "+63917x234567",
            "+09171234567",
            "09171234567890",
        ] {
            assert_eq!(normalize(input), None, "{input}");
        }
    }
}
