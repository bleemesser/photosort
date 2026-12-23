use crate::photosort_core::cli::{MediaTypeFilter, OutputFormat};
use crate::photosort_core::error::{PhotosortError, Result};
use crate::photosort_core::import::Library;
use serde::Serialize;
use std::path::PathBuf;

/// A search query with filters.
#[derive(Debug, Default)]
pub struct SearchQuery {
    pub media_type: Option<MediaTypeFilter>,
    pub date_start: Option<String>,
    pub date_end: Option<String>,
    pub extensions: Vec<String>,
    pub has_sidecar: Option<bool>,
    pub min_size: Option<i64>,
    pub max_size: Option<i64>,
    pub camera: Option<String>,
    pub lens: Option<String>,
}

/// A search result item.
#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub id: i64,
    pub filename: String,
    pub relpath: String,
    pub media_type: String,
    pub filetype: String,
    pub file_size: i64,
    pub created_at: String,
    pub camera_model: Option<String>,
    pub has_sidecar: bool,
    #[serde(skip)]
    pub full_path: PathBuf,
}

impl SearchQuery {
    /// Parse a date filter string like "2024-01-01" or "2024-01-01..2024-12-31".
    /// Bounds are normalized to the database date format (`YYYY:MM:DD`).
    pub fn parse_date_filter(date_str: &str) -> Result<(Option<String>, Option<String>)> {
        if let Some((start, end)) = date_str.split_once("..") {
            return Ok((normalize_date_bound(start)?, normalize_date_bound(end)?));
        }
        // Single date - search for that exact day
        let day = normalize_date_bound(date_str)?;
        Ok((day.clone(), day))
    }

    /// Parse a size filter string like ">10MB", "<1MB", or "5MB..50MB" into inclusive bounds.
    pub fn parse_size_filter(size_str: &str) -> Result<(Option<i64>, Option<i64>)> {
        let size_str = size_str.trim();

        // Handle range: "5MB..50MB"
        if let Some((min, max)) = size_str.split_once("..") {
            let bound = |s: &str| {
                if s.trim().is_empty() { Ok(None) } else { parse_size_value(s).map(Some) }
            };
            return Ok((bound(min)?, bound(max)?));
        }

        // Handle comparison operators
        if let Some(rest) = size_str.strip_prefix(">=") {
            return Ok((Some(parse_size_value(rest)?), None));
        }
        if let Some(rest) = size_str.strip_prefix("<=") {
            return Ok((None, Some(parse_size_value(rest)?)));
        }
        if let Some(rest) = size_str.strip_prefix('>') {
            return Ok((Some(parse_size_value(rest)?.saturating_add(1)), None));
        }
        if let Some(rest) = size_str.strip_prefix('<') {
            return Ok((None, Some(parse_size_value(rest)? - 1)));
        }

        // Exact size
        let size = parse_size_value(size_str)?;
        Ok((Some(size), Some(size)))
    }
}

/// Normalize a user-supplied date to the `YYYY:MM:DD` form used in the database,
/// accepting either dashes or colons as separators. Return `None` for an empty bound.
fn normalize_date_bound(s: &str) -> Result<Option<String>> {
    let input = s.trim();
    if input.is_empty() {
        return Ok(None);
    }
    let s = input.replace('-', ":");
    let format = time::macros::format_description!("[year]:[month]:[day]");
    time::Date::parse(&s, format)
        .map_err(|_| PhotosortError::Argument(format!("invalid date '{}', expected YYYY-MM-DD", input)))?;
    Ok(Some(s))
}

/// Parse a size value like "10MB" or "1.5GB" into bytes.
fn parse_size_value(s: &str) -> Result<i64> {
    let upper = s.trim().to_uppercase();

    let (num_part, multiplier) = if let Some(rest) = upper.strip_suffix("GB") {
        (rest, 1_073_741_824i64)
    } else if let Some(rest) = upper.strip_suffix("MB") {
        (rest, 1_048_576i64)
    } else if let Some(rest) = upper.strip_suffix("KB") {
        (rest, 1_024i64)
    } else if let Some(rest) = upper.strip_suffix('B') {
        (rest, 1i64)
    } else {
        // Assume bytes if no suffix
        (upper.as_str(), 1i64)
    };

    match num_part.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 0.0 => Ok((n * multiplier as f64) as i64),
        _ => Err(PhotosortError::Argument(format!(
            "invalid size '{}', expected a number with an optional KB, MB, or GB suffix",
            s.trim()
        ))),
    }
}

/// Execute a search query on the library.
pub fn search(lib: &Library, query: &SearchQuery) -> Result<Vec<SearchResult>> {
    let db = lib.database();
    let root = lib.root();

    // Build SQL query
    let mut sql = String::from(
        "SELECT m.id, m.filename, m.relpath, m.media_type, m.filetype, m.file_size,
                m.created_at, m.camera_model,
                (SELECT COUNT(*) FROM sidecars s WHERE s.media_id = m.id) as sidecar_count
         FROM media m
         WHERE 1=1"
    );

    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    // Media type filter
    if let Some(ref media_type) = query.media_type {
        match media_type {
            MediaTypeFilter::Image => {
                sql.push_str(" AND m.media_type = ?");
                params.push(Box::new("image".to_string()));
            }
            MediaTypeFilter::Video => {
                sql.push_str(" AND m.media_type = ?");
                params.push(Box::new("video".to_string()));
            }
            MediaTypeFilter::All => {}
        }
    }

    // Date filter - compare only the YYYY:MM:DD prefix of created_at so that the
    // time and offset parts of the stored timestamp cannot skew the bounds
    if let Some(ref start) = query.date_start {
        sql.push_str(" AND substr(m.created_at, 1, 10) >= ?");
        params.push(Box::new(start.clone()));
    }
    if let Some(ref end) = query.date_end {
        sql.push_str(" AND substr(m.created_at, 1, 10) <= ?");
        params.push(Box::new(end.clone()));
    }

    // Extension filter
    if !query.extensions.is_empty() {
        let placeholders: Vec<&str> = query.extensions.iter().map(|_| "?").collect();
        sql.push_str(&format!(" AND UPPER(m.filetype) IN ({})", placeholders.join(",")));
        for ext in &query.extensions {
            params.push(Box::new(ext.to_uppercase()));
        }
    }

    // Size filter
    if let Some(min) = query.min_size {
        sql.push_str(" AND m.file_size >= ?");
        params.push(Box::new(min));
    }
    if let Some(max) = query.max_size {
        sql.push_str(" AND m.file_size <= ?");
        params.push(Box::new(max));
    }

    // Camera filter (substring match)
    if let Some(ref camera) = query.camera {
        sql.push_str(" AND m.camera_model LIKE ?");
        params.push(Box::new(format!("%{}%", camera)));
    }

    // Lens filter (substring match)
    if let Some(ref lens) = query.lens {
        sql.push_str(" AND m.lens LIKE ?");
        params.push(Box::new(format!("%{}%", lens)));
    }

    sql.push_str(" ORDER BY m.created_at DESC");

    // Execute query
    let conn = db.connection_ref();
    let mut stmt = conn.prepare(&sql)?;

    let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();

    let rows = stmt.query_map(param_refs.as_slice(), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, i64>(8)?,
        ))
    })?;

    let mut results = Vec::new();

    for row in rows {
        let (id, filename, relpath, media_type, filetype, file_size, created_at, camera_model, sidecar_count) = row?;

        let has_sidecar = sidecar_count > 0;

        // Apply sidecar filter
        if let Some(want_sidecar) = query.has_sidecar {
            if want_sidecar != has_sidecar {
                continue;
            }
        }

        let full_path = root.join(&relpath).join(&filename);

        results.push(SearchResult {
            id,
            filename,
            relpath,
            media_type,
            filetype,
            file_size,
            created_at,
            camera_model,
            has_sidecar,
            full_path,
        });
    }

    Ok(results)
}

/// Format search results for output.
pub fn format_results(results: &[SearchResult], format: &OutputFormat) -> String {
    match format {
        OutputFormat::Paths => {
            results.iter()
                .map(|r| r.full_path.display().to_string())
                .collect::<Vec<_>>()
                .join("\n")
        }
        OutputFormat::Json => {
            serde_json::to_string_pretty(results).unwrap_or_else(|_| "[]".to_string())
        }
        OutputFormat::Table => {
            let mut output = String::new();
            output.push_str(&format!("{:<40} {:>10} {:>8} {:>10}\n", "Filename", "Size", "Type", "Date"));
            output.push_str(&format!("{}\n", "─".repeat(72)));
            for r in results {
                let size_str = format_size(r.file_size);
                let date_str = &r.created_at[..10]; // Just YYYY:MM:DD
                output.push_str(&format!(
                    "{:<40} {:>10} {:>8} {:>10}\n",
                    truncate_str(&r.filename, 40),
                    size_str,
                    r.filetype,
                    date_str
                ));
            }
            output.push_str(&format!("\nTotal: {} files", results.len()));
            output
        }
    }
}

fn format_size(bytes: i64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1_024 {
        format!("{:.1} KB", bytes as f64 / 1_024.0)
    } else {
        format!("{} B", bytes)
    }
}

fn truncate_str(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_len - 3).collect();
        format!("{}...", head)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_date_filter_single() {
        let (start, end) = SearchQuery::parse_date_filter("2024-01-15").unwrap();
        assert_eq!(start, Some("2024:01:15".to_string()));
        assert_eq!(end, Some("2024:01:15".to_string()));
    }

    #[test]
    fn test_parse_date_filter_range() {
        let (start, end) = SearchQuery::parse_date_filter("2024-01-01..2024-12-31").unwrap();
        assert_eq!(start, Some("2024:01:01".to_string()));
        assert_eq!(end, Some("2024:12:31".to_string()));
    }

    #[test]
    fn test_parse_date_filter_matches_db_prefix() {
        // bounds must be directly comparable to the first 10 chars of a stored created_at
        let stored = "2024:01:15 12:30:00.0+00:00";
        let (start, end) = SearchQuery::parse_date_filter("2024-01-15").unwrap();
        assert!(stored[..10] >= *start.unwrap());
        assert!(stored[..10] <= *end.unwrap());
    }

    #[test]
    fn test_parse_date_filter_open_ended() {
        assert_eq!(
            SearchQuery::parse_date_filter("2024-01-01..").unwrap(),
            (Some("2024:01:01".to_string()), None)
        );
        assert_eq!(
            SearchQuery::parse_date_filter("..2024-12-31").unwrap(),
            (None, Some("2024:12:31".to_string()))
        );
    }

    #[test]
    fn test_parse_size_filter_gt() {
        let (min, max) = SearchQuery::parse_size_filter(">10MB").unwrap();
        assert_eq!(min, Some(10_485_761));
        assert_eq!(max, None);
    }

    #[test]
    fn test_parse_size_filter_lt() {
        let (min, max) = SearchQuery::parse_size_filter("<1GB").unwrap();
        assert_eq!(min, None);
        assert_eq!(max, Some(1_073_741_823));
    }

    #[test]
    fn test_parse_size_filter_range() {
        let (min, max) = SearchQuery::parse_size_filter("5MB..50MB").unwrap();
        assert_eq!(min, Some(5_242_880));
        assert_eq!(max, Some(52_428_800));
    }

    #[test]
    fn test_parse_size_value() {
        assert_eq!(parse_size_value("1.5KB").unwrap(), 1536);
        assert!(parse_size_value("big").is_err());
        assert!(parse_size_value("-1MB").is_err());
        assert_eq!(parse_size_value("100").unwrap(), 100);
        assert_eq!(parse_size_value("1KB").unwrap(), 1024);
        assert_eq!(parse_size_value("10MB").unwrap(), 10_485_760);
        assert_eq!(parse_size_value("1GB").unwrap(), 1_073_741_824);
    }
}
