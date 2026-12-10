//! Friendly coordinate entry parsing (#55).

use thiserror::Error;

/// Which coordinate axis a parse targets; determines range and suffixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinateKind {
    Latitude,
    Longitude,
}

impl CoordinateKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Latitude => "Latitude",
            Self::Longitude => "Longitude",
        }
    }

    #[must_use]
    pub const fn range(self) -> (f64, f64) {
        match self {
            Self::Latitude => (-90.0, 90.0),
            Self::Longitude => (-180.0, 180.0),
        }
    }

    #[must_use]
    pub const fn range_label(self) -> &'static str {
        match self {
            Self::Latitude => "-90 to 90",
            Self::Longitude => "-180 to 180",
        }
    }
}

/// Why a coordinate string could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoordinateParseError {
    #[error("{kind} must be a number ({range})", kind = kind.label(), range = kind.range_label())]
    InvalidNumber { kind: CoordinateKind },
    #[error("{kind} must be between {min} and {max}", kind = kind.label(), min = kind.range().0, max = kind.range().1)]
    OutOfRange { kind: CoordinateKind },
    #[error("{kind} suffix must be {expected}", kind = kind.label(), expected = expected)]
    WrongHemisphere {
        kind: CoordinateKind,
        expected: &'static str,
    },
    #[error("{kind} cannot combine a '-' sign with a hemisphere suffix", kind = kind.label())]
    ConflictingSign { kind: CoordinateKind },
}

impl CoordinateParseError {
    #[must_use]
    pub const fn kind(&self) -> CoordinateKind {
        match self {
            Self::InvalidNumber { kind }
            | Self::OutOfRange { kind }
            | Self::WrongHemisphere { kind, .. }
            | Self::ConflictingSign { kind } => *kind,
        }
    }
}

/// Parses a latitude: signed decimal (`41.25`, `-41.25`) or suffixed
/// (`41.25°N`, `33.86°S`), degree symbol and surrounding whitespace tolerated.
pub fn parse_latitude(input: &str) -> Result<f64, CoordinateParseError> {
    parse_coordinate(input, CoordinateKind::Latitude)
}

/// Parses a longitude: signed decimal (`-120.97`) or suffixed
/// (`120.9762°W`, `151.21°E`), degree symbol and surrounding whitespace tolerated.
pub fn parse_longitude(input: &str) -> Result<f64, CoordinateParseError> {
    parse_coordinate(input, CoordinateKind::Longitude)
}

/// Parses a latitude/longitude pair, validating each against its own axis.
pub fn parse_coordinates(lat: &str, lon: &str) -> Result<(f64, f64), CoordinateParseError> {
    Ok((parse_latitude(lat)?, parse_longitude(lon)?))
}

/// Builds an OpenStreetMap search URL for a typed place query, for handoff to
/// the OS browser (`cx.open_url`). The shipped binary makes no network call
/// itself; the browser performs the lookup. Returns `None` for an empty query.
#[must_use]
pub fn build_map_search_url(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut encoded = String::with_capacity(trimmed.len());
    for byte in trimmed.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    Some(format!(
        "https://www.openstreetmap.org/search?query={encoded}"
    ))
}

fn parse_coordinate(input: &str, kind: CoordinateKind) -> Result<f64, CoordinateParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CoordinateParseError::InvalidNumber { kind });
    }

    // Optional hemisphere suffix (N/S for latitude, E/W for longitude).
    let mut rest = trimmed;
    let mut suffix: Option<char> = None;
    if let Some(last) = rest.chars().last()
        && matches!(last, 'N' | 'S' | 'E' | 'W' | 'n' | 's' | 'e' | 'w')
    {
        suffix = Some(last.to_ascii_uppercase());
        rest = rest[..rest.len() - last.len_utf8()].trim_end();
    }
    // Optional degree symbol, with or without a suffix.
    if let Some(without_degree) = rest.strip_suffix('°') {
        rest = without_degree.trim_end();
    }
    if rest.is_empty() {
        return Err(CoordinateParseError::InvalidNumber { kind });
    }

    if let Some(hemisphere) = suffix {
        let (valid, expected) = match kind {
            CoordinateKind::Latitude => (matches!(hemisphere, 'N' | 'S'), "N or S"),
            CoordinateKind::Longitude => (matches!(hemisphere, 'E' | 'W'), "E or W"),
        };
        if !valid {
            return Err(CoordinateParseError::WrongHemisphere { kind, expected });
        }
        if rest.starts_with('-') {
            return Err(CoordinateParseError::ConflictingSign { kind });
        }
    }

    let value: f64 = rest
        .parse()
        .map_err(|_| CoordinateParseError::InvalidNumber { kind })?;
    if !value.is_finite() {
        return Err(CoordinateParseError::InvalidNumber { kind });
    }

    let signed = match suffix {
        Some('S' | 'W') => -value.abs(),
        Some(_) => value.abs(),
        None => value,
    };
    let (min, max) = kind.range();
    if !(min..=max).contains(&signed) {
        return Err(CoordinateParseError::OutOfRange { kind });
    }
    Ok(signed)
}

#[cfg(test)]
mod tests {
    use super::{build_map_search_url, parse_coordinates, parse_latitude, parse_longitude};

    #[test]
    fn signed_decimal_forms_parse() {
        assert_eq!(parse_latitude("41.25"), Ok(41.25));
        assert_eq!(parse_latitude("-41.25"), Ok(-41.25));
        assert_eq!(parse_longitude("-120.97"), Ok(-120.97));
        assert_eq!(parse_longitude("+151.21"), Ok(151.21));
        assert_eq!(parse_latitude("  41.25  "), Ok(41.25));
        assert_eq!(
            parse_coordinates("14.5995", "120.9842"),
            Ok((14.5995, 120.9842))
        );
        assert_eq!(parse_coordinates("-90", "180"), Ok((-90.0, 180.0)));
        assert_eq!(parse_coordinates("90", "-180"), Ok((90.0, -180.0)));
    }

    #[test]
    fn suffixed_hemisphere_forms_parse() {
        assert_eq!(parse_latitude("41.25°N"), Ok(41.25));
        assert_eq!(parse_latitude("33.86°S"), Ok(-33.86));
        assert_eq!(parse_longitude("120.9762°W"), Ok(-120.9762));
        assert_eq!(parse_longitude("151.21°E"), Ok(151.21));
        // Lowercase, degree-less, and spaced suffixes are the same form.
        assert_eq!(parse_latitude("41.25n"), Ok(41.25));
        assert_eq!(parse_longitude("120.97 w"), Ok(-120.97));
        assert_eq!(parse_latitude("41.25 ° N"), Ok(41.25));
        assert_eq!(parse_longitude("+120.97°W"), Ok(-120.97));
    }

    #[test]
    fn degree_symbol_alone_is_tolerated() {
        assert_eq!(parse_latitude("41.25°"), Ok(41.25));
        assert_eq!(parse_longitude("-120.97°"), Ok(-120.97));
        assert_eq!(parse_latitude("41.25 °"), Ok(41.25));
    }

    #[test]
    fn invalid_and_out_of_range_forms_fail() {
        assert!(parse_latitude("").is_err());
        assert!(parse_latitude("   ").is_err());
        assert!(parse_latitude("abc").is_err());
        assert!(parse_latitude("NaN").is_err());
        assert!(parse_longitude("inf").is_err());
        assert!(parse_longitude("-inf").is_err());
        assert!(parse_latitude("41.25.5").is_err());
        assert!(parse_latitude("41°25").is_err());
        assert!(parse_latitude("95").is_err());
        assert!(parse_latitude("90.0001°N").is_err());
        assert!(parse_latitude("-90.1").is_err());
        assert!(parse_longitude("181").is_err());
        assert!(parse_longitude("180.1°W").is_err());
        assert!(parse_longitude("-181").is_err());
    }

    #[test]
    fn map_search_url_encodes_query_for_browser_handoff() {
        assert_eq!(
            build_map_search_url("Paris"),
            Some("https://www.openstreetmap.org/search?query=Paris".to_owned())
        );
        assert_eq!(
            build_map_search_url("  New York, NY  "),
            Some("https://www.openstreetmap.org/search?query=New%20York%2C%20NY".to_owned())
        );
        // Non-ASCII is UTF-8 percent-encoded; unreserved characters pass through.
        assert_eq!(
            build_map_search_url("München Hbf-1.2~x"),
            Some("https://www.openstreetmap.org/search?query=M%C3%BCnchen%20Hbf-1.2~x".to_owned())
        );
        assert_eq!(build_map_search_url(""), None);
        assert_eq!(build_map_search_url("   "), None);
    }

    #[test]
    fn wrong_hemisphere_and_conflicting_sign_fail() {
        // Latitude takes only N/S; longitude only E/W.
        assert!(parse_latitude("10°E").is_err());
        assert!(parse_latitude("10°W").is_err());
        assert!(parse_longitude("10°N").is_err());
        assert!(parse_longitude("10°S").is_err());
        // A leading '-' must not be combined with a hemisphere suffix.
        assert!(parse_latitude("-41.25°N").is_err());
        assert!(parse_latitude("-33.86°S").is_err());
        assert!(parse_longitude("-120.97°W").is_err());
    }
}
