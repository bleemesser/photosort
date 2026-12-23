use crate::photosort_core::error::{PhotosortError, Result};
use crate::photosort_core::media::{ExifMetadata, MediaType};
use exiftool::{ExifTool, ExifToolError};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use std::time::SystemTime;
use time::{OffsetDateTime, PrimitiveDateTime, UtcOffset};

/// Date format used in EXIF data.
const EXIF_DATE_FORMAT: &[time::format_description::FormatItem] =
    time::macros::format_description!("[year]:[month]:[day] [hour]:[minute]:[second]");

const EXIF_OFFSET_FORMAT: &[time::format_description::FormatItem] =
    time::macros::format_description!("[offset_hour]:[offset_minute]");

/// Raw EXIF data from exiftool. Every field is a Value because exiftool prints any tag that
/// looks like a number as one, for example a camera model of "300".
#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "PascalCase")]
struct RawExifInfo {
    #[serde(default)]
    date_time_original: Option<Value>,
    #[serde(default)]
    create_date: Option<Value>,
    #[serde(default)]
    media_create_date: Option<Value>,
    /// Local capture time with offset, written by Apple devices to videos.
    #[serde(default)]
    creation_date: Option<Value>,
    /// Local capture time with offset, written by Sony cameras to videos.
    #[serde(default)]
    creation_date_value: Option<Value>,
    #[serde(default)]
    offset_time_original: Option<Value>,
    #[serde(default)]
    offset_time_digitized: Option<Value>,
    #[serde(default)]
    offset_time: Option<Value>,
    #[serde(default)]
    make: Option<Value>,
    #[serde(default)]
    model: Option<Value>,
    #[serde(rename = "LensModel", default)]
    lens_model: Option<Value>,
    #[serde(default)]
    focal_length: Option<Value>,  // Can be string "50 mm" or number
    #[serde(rename = "FNumber", default)]
    f_number: Option<Value>,      // Can be string or number
    #[serde(default)]
    exposure_time: Option<Value>, // Can be string "1/250" or number 0.004
    #[serde(rename = "ISO", default)]
    iso: Option<Value>,           // Can be string or number
    #[serde(rename = "GPSLatitude", default)]
    gps_latitude: Option<Value>,  // Can be string "45 deg 30' 16.91\" N" or number
    #[serde(rename = "GPSLongitude", default)]
    gps_longitude: Option<Value>, // Can be string "122 deg 40' 30.12\" W" or number
}

/// Helper to extract f64 from Value (handles both string and number)
fn value_to_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            // Try to parse GPS coordinates like "45 deg 30' 16.91\" N"
            if let Some(degrees) = parse_gps_string(s) {
                return Some(degrees);
            }
            // Try simple float parse
            s.trim().parse().ok()
        }
        _ => None,
    }
}

/// Parse GPS string like "45 deg 30' 16.91\" N" to decimal degrees
fn parse_gps_string(s: &str) -> Option<f64> {
    // Handle empty strings
    if s.trim().is_empty() {
        return None;
    }

    // Pattern: "45 deg 30' 16.91\" N" or similar
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }

    let degrees: f64 = parts[0].parse().ok()?;
    let minutes_str = parts[2].trim_end_matches('\'');
    let minutes: f64 = minutes_str.parse().ok()?;
    let seconds_str = parts[3].trim_end_matches('"').trim_end_matches('\'');
    let seconds: f64 = seconds_str.parse().ok()?;
    let direction = parts.get(4).and_then(|s| s.chars().next());

    let mut result = degrees + (minutes / 60.0) + (seconds / 3600.0);

    // South and West are negative
    if direction == Some('S') || direction == Some('W') {
        result = -result;
    }

    Some(result)
}

/// Helper to extract i32 from Value
fn value_to_i32(v: &Value) -> Option<i32> {
    match v {
        Value::Number(n) => n.as_i64().map(|i| i as i32),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Helper to extract String from Value (for display-friendly values)
fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                // Format exposure time nicely if it's a decimal
                if f < 1.0 && f > 0.0 {
                    let denom = (1.0 / f).round() as i32;
                    Some(format!("1/{}", denom))
                } else {
                    Some(format!("{}", f))
                }
            } else {
                Some(n.to_string())
            }
        }
        _ => None,
    }
}

/// Result of extracting metadata from a file.
pub struct ExtractedMetadata {
    pub created_at: OffsetDateTime,
    pub exif: ExifMetadata,
}

/// Read the text of a tag that exiftool may have printed as a number.
fn value_to_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Fail unless exiftool can be run. Without it every file would get a wrong date.
pub fn require_exiftool() -> Result<()> {
    if exiftool_available() {
        return Ok(());
    }
    Err(PhotosortError::Exiftool(
        "exiftool was not found in PATH. It is needed to read capture dates, so no files were \
         added. Install it from https://exiftool.org or your package manager, then run this again."
            .to_string(),
    ))
}

/// Extract metadata from a media file using exiftool.
///
/// Fails only if exiftool itself stops working. A file that it cannot parse gets the date of
/// the file and no metadata.
pub fn extract_metadata(
    exiftool: &mut ExifTool,
    path: &Path,
    media_type: MediaType,
) -> Result<ExtractedMetadata> {
    // QuickTime stores UTC. This makes exiftool print it as local time with an offset
    let args: &[&str] = match media_type {
        MediaType::Video => &["-api", "QuickTimeUTC=1"],
        MediaType::Image => &[],
    };
    // absolute, since exiftool would read a leading dash as an option
    let absolute = std::path::absolute(path)?;
    let raw: RawExifInfo = if absolute.to_string_lossy().contains(['\n', '\r']) {
        // arguments are sent one per line, so the rest of this name would be read as options
        log::warn!("{:?}: not reading metadata, the name contains a line break", path);
        RawExifInfo::default()
    } else {
        match exiftool.read_metadata(&absolute, args) {
            Ok(raw) => raw,
            Err(
                e @ (ExifToolError::ExifToolNotFound(_)
                | ExifToolError::Io(_)
                | ExifToolError::ProcessTerminated
                | ExifToolError::StderrDisconnected),
            ) => {
                return Err(PhotosortError::MetadataExtraction {
                    path: path.to_path_buf(),
                    reason: e.to_string(),
                });
            }
            Err(e) => {
                log::warn!("No metadata in {}, using the file date: {}", path.display(), e);
                RawExifInfo::default()
            }
        }
    };

    let created_at = capture_date(&raw, media_type)
        .or_else(|| file_date(path))
        .unwrap_or_else(|| {
            log::warn!(
                "Could not determine creation date for {}, using current time",
                path.display()
            );
            OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
        });

    // Extract aperture (f-number)
    let aperture = raw.f_number.as_ref().and_then(|v| {
        match v {
            Value::Number(n) => n.as_f64().map(|f| format!("f/{:.1}", f)),
            Value::String(s) => Some(s.clone()),
            _ => None,
        }
    });

    let exif = ExifMetadata {
        camera_make: raw.make.as_ref().and_then(value_to_text),
        camera_model: raw.model.as_ref().and_then(value_to_text),
        lens: raw.lens_model.as_ref().and_then(value_to_text),
        focal_length: raw.focal_length.as_ref().and_then(value_to_string),
        aperture,
        shutter_speed: raw.exposure_time.as_ref().and_then(value_to_string),
        iso: raw.iso.as_ref().and_then(value_to_i32),
        gps_lat: raw.gps_latitude.as_ref().and_then(value_to_f64),
        gps_lon: raw.gps_longitude.as_ref().and_then(value_to_f64),
    };

    Ok(ExtractedMetadata { created_at, exif })
}

/// Get the capture time from metadata, preferring tags that carry their own offset.
fn capture_date(raw: &RawExifInfo, media_type: MediaType) -> Option<OffsetDateTime> {
    let digitized_offset = raw.offset_time_digitized.as_ref().or(raw.offset_time.as_ref());
    let tags = match media_type {
        MediaType::Image => vec![
            (&raw.create_date, digitized_offset),
            (&raw.date_time_original, raw.offset_time_original.as_ref()),
        ],
        MediaType::Video => vec![
            (&raw.creation_date, None),
            (&raw.creation_date_value, None),
            (&raw.date_time_original, raw.offset_time_original.as_ref()),
            (&raw.create_date, None),
            (&raw.media_create_date, None),
        ],
    };
    tags.into_iter().find_map(|(date, offset)| {
        let offset = offset.and_then(Value::as_str);
        parse_exif_date(date.as_ref()?.as_str()?, offset)
            .ok()
            // 1904 is the zero of the QuickTime clock, written by devices without a date
            .filter(|d| d.year() > 1904)
    })
}

/// Get the earlier of a file's creation and modification times. Copying a file resets the
/// first but usually keeps the second.
fn file_date(path: &Path) -> Option<OffsetDateTime> {
    let metadata = std::fs::metadata(path).ok()?;
    let times: [Option<SystemTime>; 2] = [metadata.modified().ok(), metadata.created().ok()];
    times
        .into_iter()
        .flatten()
        .map(|t| to_local(t.into()))
        // 1970 and 1980 are the zeros of the Unix and FAT clocks
        .filter(|t| t.year() > 1980)
        .min()
}

/// Parse an EXIF date string. An offset or `Z` in the string wins over `offset_str`, and
/// without either the local timezone is assumed. A `Z` time is converted to local time.
fn parse_exif_date(date_str: &str, offset_str: Option<&str>) -> Result<OffsetDateTime> {
    let invalid = || PhotosortError::InvalidDateFormat(date_str.to_string());
    let (date, rest) = date_str.split_at_checked(19).ok_or_else(invalid)?;
    let date_time = PrimitiveDateTime::parse(date, EXIF_DATE_FORMAT)
        .map_err(|e| PhotosortError::InvalidDateFormat(e.to_string()))?;

    // rest is an optional fraction, then an optional offset, then sometimes " DST"
    let rest = match rest.strip_prefix('.') {
        Some(fraction) => fraction.trim_start_matches(|c: char| c.is_ascii_digit()),
        None => rest,
    };
    let zone = rest.split_whitespace().next().or(offset_str).unwrap_or_default();
    if zone == "Z" {
        return Ok(to_local(date_time.assume_utc()));
    }
    let offset = UtcOffset::parse(zone, EXIF_OFFSET_FORMAT)
        .unwrap_or_else(|_| local_offset_of(date_time));
    Ok(date_time.assume_offset(offset))
}

fn to_local(t: OffsetDateTime) -> OffsetDateTime {
    t.to_offset(UtcOffset::local_offset_at(t).unwrap_or(UtcOffset::UTC))
}

/// Get the local timezone offset in effect at a local date and time.
fn local_offset_of(local: PrimitiveDateTime) -> UtcOffset {
    let offset_at = |t| UtcOffset::local_offset_at(t).unwrap_or(UtcOffset::UTC);
    let guess = offset_at(local.assume_utc());
    offset_at(local.assume_offset(guess))
}

/// Check if exiftool is available on the system.
pub fn exiftool_available() -> bool {
    std::process::Command::new("exiftool")
        .arg("-ver")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_exif_date() {
        let date = parse_exif_date("2024:05:21 12:30:00", Some("+09:00"));
        assert!(date.is_ok());
        let dt = date.unwrap();
        assert_eq!(dt.year(), 2024);
        assert_eq!(dt.month() as u8, 5);
        assert_eq!(dt.day(), 21);
    }

    #[test]
    fn test_parse_exif_date_without_offset() {
        let date = parse_exif_date("2024:12:25 08:00:00", None);
        assert!(date.is_ok());
    }

    #[test]
    fn test_parse_exif_date_with_embedded_offset() {
        for s in [
            "2024:07:01 21:30:00-04:00",
            "2024:07:01 21:30:00.25-04:00",
            "2024:07:01 21:30:00-04:00 DST",
        ] {
            let dt = parse_exif_date(s, Some("+09:00")).unwrap();
            assert_eq!((dt.day(), dt.hour()), (1, 21), "{s}");
            assert_eq!(dt.offset().whole_hours(), -4, "{s}");
        }
        let utc = parse_exif_date("2024:07:02 01:30:00Z", None).unwrap();
        assert_eq!(utc.unix_timestamp(), 1_719_883_800);
        assert!(parse_exif_date("0000:00:00 00:00:00", None).is_err());
        assert!(parse_exif_date("2024:07:0\u{e9}", None).is_err());
    }

    #[test]
    fn test_parse_empty_date() {
        let date = parse_exif_date("", None);
        assert!(date.is_err());
    }

    #[test]
    fn test_parse_gps_string() {
        // Test latitude parsing
        let lat = parse_gps_string("45 deg 30' 16.91\" N");
        assert!(lat.is_some());
        let lat_val = lat.unwrap();
        assert!((lat_val - 45.50469722).abs() < 0.0001);

        // Test longitude parsing with West (negative)
        let lon = parse_gps_string("122 deg 40' 30.12\" W");
        assert!(lon.is_some());
        let lon_val = lon.unwrap();
        assert!(lon_val < 0.0); // West should be negative
        assert!((lon_val - (-122.675033)).abs() < 0.0001);

        // Empty string should return None
        assert!(parse_gps_string("").is_none());
        assert!(parse_gps_string("   ").is_none());
    }

    #[test]
    fn test_value_to_f64() {
        use serde_json::json;

        // Number value
        let num = json!(45.5);
        assert_eq!(value_to_f64(&num), Some(45.5));

        // GPS string value
        let gps_str = json!("45 deg 30' 16.91\" N");
        let result = value_to_f64(&gps_str);
        assert!(result.is_some());
        assert!((result.unwrap() - 45.50469722).abs() < 0.0001);

        // Simple number string
        let num_str = json!("123.45");
        assert_eq!(value_to_f64(&num_str), Some(123.45));
    }

    #[test]
    fn test_value_to_string_exposure() {
        use serde_json::json;

        // Fraction string stays as-is
        let frac = json!("1/250");
        assert_eq!(value_to_string(&frac), Some("1/250".to_string()));

        // Decimal number gets converted to fraction
        let decimal = json!(0.004);
        let result = value_to_string(&decimal).unwrap();
        assert_eq!(result, "1/250");

        // Longer exposure
        let long_exp = json!(0.5);
        let result = value_to_string(&long_exp).unwrap();
        assert_eq!(result, "1/2");
    }
}
