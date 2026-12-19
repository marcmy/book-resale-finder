use crate::model::{Estimate, Identifier, OutputFormat, ResultRow};
use anyhow::{Context, Result, bail};
use csv::{ReaderBuilder, Terminator, WriterBuilder};
use regex::Regex;
use rust_xlsxwriter::{Format, FormatAlign, Table, TableColumn, TableStyle, Workbook};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const HEADERS: [&str; 5] = ["ASIN", "TITLE", "LOWEST", "CONDITION", "LISTING"];

pub fn read_asins(path: &Path) -> Result<Vec<String>> {
    if !path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("csv"))
    {
        bail!("The input file must be a CSV file.");
    }
    let mut reader = ReaderBuilder::new()
        .flexible(true)
        .from_path(path)
        .with_context(|| format!("Could not open input file: {}", path.display()))?;
    let headers = reader
        .headers()
        .context("The CSV header could not be read as UTF-8")?;
    if headers.is_empty() {
        bail!("The CSV file has no header row.");
    }
    let Some(column) = headers
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            s.trim_start_matches('\u{feff}')
                .trim()
                .eq_ignore_ascii_case("asin")
                .then_some(i)
        })
        .last()
    else {
        bail!("The CSV file must contain a column named \"ASIN\".");
    };
    let mut ids = Vec::new();
    for record in reader.records() {
        let record = record.context("The CSV file could not be parsed as UTF-8")?;
        if let Some(value) = record.get(column).map(str::trim).filter(|s| !s.is_empty()) {
            ids.push(value.to_owned());
        }
    }
    if ids.is_empty() {
        bail!("The \"ASIN\" column contains no identifiers.");
    }
    Ok(ids)
}

fn compact(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .flat_map(char::to_uppercase)
        .collect()
}

fn isbn10_checksum(s: &[u8]) -> bool {
    (0..10)
        .map(|i| {
            u32::try_from(10 - i).expect("small index")
                * if s[i] == b'X' {
                    10
                } else {
                    u32::from(s[i] - b'0')
                }
        })
        .sum::<u32>()
        % 11
        == 0
}

fn convert_isbn10(s: &str) -> String {
    let body = format!("978{}", &s[..9]);
    let weighted_sum = body
        .bytes()
        .enumerate()
        .map(|(i, b)| u32::from(b - b'0') * if i % 2 == 0 { 1 } else { 3 })
        .sum::<u32>();
    format!("{body}{}", (10 - weighted_sum % 10) % 10)
}

pub fn normalize_identifier(raw: &str) -> Identifier {
    static AMAZON_PRODUCT_PATH: OnceLock<Regex> = OnceLock::new();
    let original = raw.trim();
    let re = AMAZON_PRODUCT_PATH.get_or_init(|| {
        Regex::new(r"(?i-u:/(?:dp|gp/product|gp/aw/d|gp/offer-listing)/([A-Z0-9]{10})(?:[/?]|$))")
            .expect("static pattern")
    });
    let candidate = re
        .captures(original)
        .and_then(|m| m.get(1))
        .map(|m| m.as_str().to_ascii_uppercase())
        .unwrap_or_else(|| compact(original));
    let b = candidate.as_bytes();
    if b.len() == 13 && b.iter().all(u8::is_ascii_digit) {
        // Match Python: send 13-digit values to Browse even when their checksum is wrong.
        return Identifier {
            original: original.into(),
            isbn13: Some(candidate),
            asin: None,
            query: None,
        };
    }
    if b.len() == 10
        && b[..9].iter().all(u8::is_ascii_digit)
        && (b[9].is_ascii_digit() || b[9] == b'X')
    {
        if isbn10_checksum(b) {
            return Identifier {
                original: original.into(),
                isbn13: Some(convert_isbn10(&candidate)),
                asin: None,
                query: None,
            };
        }
        return Identifier {
            original: original.into(),
            isbn13: None,
            asin: None,
            query: Some(candidate),
        };
    }
    if b.len() == 10 && b.iter().all(u8::is_ascii_alphanumeric) {
        return Identifier {
            original: original.into(),
            isbn13: None,
            asin: Some(candidate),
            query: None,
        };
    }
    Identifier {
        original: original.into(),
        isbn13: None,
        asin: None,
        query: (!original.is_empty()).then(|| original.to_owned()),
    }
}

pub fn estimate(
    input: &Path,
    retry_unmatched: bool,
    include_shipping: bool,
    shipping_item_limit: usize,
) -> Result<Estimate> {
    let ids = read_asins(input)?;
    let mut unique = HashMap::new();
    for raw in &ids {
        let id = normalize_identifier(raw);
        unique
            .entry(id.primary().to_lowercase())
            .or_insert(id.isbn13.is_some());
    }
    let n = unique.len();
    let isbn_count = unique.values().filter(|p| **p).count();
    Ok(Estimate {
        total_identifiers: ids.len(),
        unique_identifiers: n,
        isbn_identifiers: isbn_count,
        search_min: n,
        search_max: n.saturating_add(if retry_unmatched { isbn_count } else { 0 }),
        item_detail_max: if include_shipping {
            n.saturating_mul(shipping_item_limit.max(1))
        } else {
            0
        },
    })
}

fn ebay_search_url(asin: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("_nkw", asin.trim())
        .finish();
    format!("https://www.ebay.com/sch/i.html?{query}")
}

fn safe_ebay_listing(value: &str) -> bool {
    value.len() <= 2048
        && url::Url::parse(value).is_ok_and(|link| {
            link.scheme() == "https"
                && link.username().is_empty()
                && link.password().is_none()
                && link.domain().is_some_and(|d| {
                    [
                        "com", "ca", "co.uk", "com.au", "de", "fr", "it", "es", "at", "ch", "ie",
                        "nl", "be", "pl",
                    ]
                    .iter()
                    .any(|tld| {
                        let domain = format!("ebay.{tld}");
                        d == domain || d.strip_suffix(&domain).is_some_and(|s| s.ends_with('.'))
                    })
                })
        })
}

fn csv_text(value: &str) -> Cow<'_, str> {
    // eBay listing titles and input identifiers are untrusted spreadsheet text.
    // Escape only values a spreadsheet could interpret as formulas/commands.
    if value.starts_with(['\t', '\r', '\n']) || value.trim_start().starts_with(['=', '+', '-', '@'])
    {
        Cow::Owned(format!("'{value}"))
    } else {
        Cow::Borrowed(value)
    }
}

fn write_csv(rows: &[ResultRow], mut output: impl Write) -> Result<()> {
    output.write_all(b"\xef\xbb\xbf")?;
    let mut writer = WriterBuilder::new()
        .terminator(Terminator::Any(b'\n'))
        .from_writer(output);
    writer.write_record(HEADERS)?;
    for row in rows {
        let asin = csv_text(&row.asin);
        if let Some(offer) = &row.offer {
            let price = format!("{:?}", offer.best_price);
            let title = csv_text(&offer.title);
            let condition = csv_text(&offer.condition);
            let link = csv_text(&offer.listing_url);
            writer.write_record([
                asin.as_ref(),
                title.as_ref(),
                &price,
                condition.as_ref(),
                link.as_ref(),
            ])?;
        } else {
            writer.write_record([asin.as_ref(), "", "", "", ""])?;
        }
    }
    writer.flush()?;
    Ok(())
}

fn write_xlsx(rows: &[ResultRow], output: &mut fs::File) -> Result<()> {
    let mut book = Workbook::new();
    let sheet = book.add_worksheet();
    sheet.set_name("Results")?.set_freeze_panes(1, 0)?;
    sheet
        .set_zoom(90)
        .set_print_fit_to_pages(1, 0)
        .set_row_height(0, 24)?;
    for (col, inches) in [1.5, 5.0, 1.5, 1.5, 8.0].into_iter().enumerate() {
        sheet.set_column_width(col as u16, (inches * 96.0 - 5.0) / 7.0)?;
    }
    let top = Format::new().set_align(FormatAlign::Top).set_text_wrap();
    let currency = Format::new()
        .set_num_format("$0.00")
        .set_align(FormatAlign::Right)
        .set_align(FormatAlign::Top);
    let header = Format::new()
        .set_bold()
        .set_font_color("FFFFFF")
        .set_background_color("167447")
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter);
    if rows.is_empty() {
        sheet
            .write_row_with_format(0, 0, HEADERS, &header)?
            .autofilter(0, 0, 0, 4)?;
    } else {
        let columns = HEADERS.map(|name| {
            TableColumn::new()
                .set_header(name)
                .set_header_format(&header)
        });
        let table = Table::new()
            .set_name("BookResaleResults")
            .set_columns(&columns)
            .set_style(TableStyle::Medium4);
        sheet.add_table(
            0,
            0,
            u32::try_from(rows.len()).context("Too many rows for Excel")?,
            4,
            &table,
        )?;
    }
    for (index, row) in rows.iter().enumerate() {
        let line = u32::try_from(index + 1)?;
        let search_url = ebay_search_url(&row.asin);
        if search_url.len() <= 2048 {
            sheet.write_url_with_text(line, 0, search_url.as_str(), &row.asin)?;
        } else {
            sheet.write_string(line, 0, &row.asin)?;
        }
        if let Some(offer) = &row.offer {
            sheet.write_string_with_format(line, 1, &offer.title, &top)?;
            sheet.write_number_with_format(line, 2, offer.best_price, &currency)?;
            sheet.write_string_with_format(line, 3, &offer.condition, &top)?;
            if safe_ebay_listing(&offer.listing_url) {
                sheet.write_url(line, 4, offer.listing_url.as_str())?;
            } else if !offer.listing_url.is_empty() {
                sheet.write_string_with_format(line, 4, &offer.listing_url, &top)?;
            }
        }
    }
    book.save_to_writer(output)?;
    Ok(())
}

pub(crate) fn export(
    rows: &[ResultRow],
    dir: &Path,
    prefix: &str,
    format: OutputFormat,
) -> Result<Vec<PathBuf>> {
    if prefix.is_empty()
        || prefix.ends_with(['.', ' '])
        || prefix
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        bail!("The output prefix must be a plain file name, without path separators.");
    }
    fs::create_dir_all(dir)
        .with_context(|| format!("Could not create output directory: {}", dir.display()))?;
    let stem = format!("{prefix}_{}", chrono::Local::now().format("%Y%m%d_%H%M%S"));
    let extensions = match format {
        OutputFormat::Csv => &["csv"][..],
        OutputFormat::Xlsx => &["xlsx"][..],
        OutputFormat::Both => &["csv", "xlsx"][..],
    };
    let paths = (0..1000)
        .map(|n| {
            let name = if n == 0 {
                stem.clone()
            } else {
                format!("{stem}_{n}")
            };
            extensions
                .iter()
                .map(|ext| dir.join(format!("{name}.{ext}")))
                .collect::<Vec<_>>()
        })
        .find(|paths| paths.iter().all(|p| !p.exists()))
        .context("Could not find unused output filenames")?;
    // Stage both formats before publishing either; never overwrite an existing export.
    let mut staged = Vec::with_capacity(extensions.len());
    for ext in extensions {
        let mut stage = tempfile::NamedTempFile::new_in(dir)?;
        match *ext {
            "csv" => write_csv(rows, stage.as_file_mut()).context("Could not write CSV results")?,
            _ => write_xlsx(rows, stage.as_file_mut()).context("Could not write XLSX results")?,
        }
        staged.push(stage);
    }
    let mut published = Vec::with_capacity(paths.len());
    for (stage, path) in staged.into_iter().zip(paths) {
        if let Err(e) = stage.persist_noclobber(&path) {
            for prior in &published {
                let _ = fs::remove_file(prior);
            }
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("Could not publish {}", path.display()));
        }
        published.push(path);
    }
    Ok(published)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Offer;

    #[test]
    fn normalizes_isbn_and_asin_without_losing_original_value() {
        let isbn = normalize_identifier(" 030-6406152 ");
        assert_eq!(isbn.original, "030-6406152");
        assert_eq!(isbn.isbn13.as_deref(), Some("9780306406157"));
        assert_eq!(
            normalize_identifier("https://www.amazon.com/Title/dp/b000hcwbcg/?tag=x")
                .asin
                .as_deref(),
            Some("B000HCWBCG")
        );
        assert_eq!(
            normalize_identifier("0306406153").query.as_deref(),
            Some("0306406153")
        );
        assert_eq!(
            normalize_identifier("9780000000001").isbn13.as_deref(),
            Some("9780000000001")
        );
    }

    #[test]
    fn estimates_by_deduped_normalized_identifier_from_keepa_csv() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("master.CSV");
        fs::write(&input, "\u{feff}Page, AsIn ,Unused\r\n1,0306406152,\r\n2,9780306406157,\r\n3,B000HCWBCG,\r\n4,,\r\n").unwrap();
        let estimate = estimate(&input, true, true, 3).unwrap();
        assert_eq!(
            (
                estimate.total_identifiers,
                estimate.unique_identifiers,
                estimate.isbn_identifiers
            ),
            (3, 2, 1)
        );
        assert_eq!(
            (
                estimate.search_min,
                estimate.search_max,
                estimate.item_detail_max,
                estimate.total_max()
            ),
            (2, 3, 6, 9)
        );
        assert_eq!(
            super::estimate(&input, false, false, 3)
                .unwrap()
                .total_max(),
            2
        );
    }

    #[test]
    fn writes_both_exports_with_compatible_headers_plain_values_and_blank_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let rows = [
            ResultRow {
                asin: "0306406152".into(),
                offer: Some(Offer {
                    title: "A test book".into(),
                    best_price: 12.34,
                    condition: "Very Good".into(),
                    listing_url: "https://www.ebay.com/itm/123".into(),
                    ..Offer::default()
                }),
            },
            ResultRow {
                asin: "B000HCWBCG".into(),
                offer: None,
            },
        ];
        let paths = export(&rows, tmp.path(), "results", OutputFormat::Both).unwrap();
        assert_eq!(paths[0].extension().unwrap(), "csv");
        assert_eq!(paths[1].extension().unwrap(), "xlsx");
        let csv = fs::read(&paths[0]).unwrap();
        assert_eq!(
            std::str::from_utf8(&csv).unwrap(),
            "\u{feff}ASIN,TITLE,LOWEST,CONDITION,LISTING\n0306406152,A test book,12.34,Very Good,https://www.ebay.com/itm/123\nB000HCWBCG,,,,\n"
        );
        assert!(fs::read(&paths[1]).unwrap().starts_with(b"PK"));
        let other = export(&rows, tmp.path(), "results", OutputFormat::Both).unwrap();
        assert_ne!(paths, other);
    }

    #[test]
    fn escapes_spreadsheet_formulas_but_keeps_ordinary_text_plain() {
        assert_eq!(csv_text("The Book"), "The Book");
        assert_eq!(csv_text(" =1+1"), "' =1+1");
        assert_eq!(csv_text("\tx"), "'\tx");
        assert!(safe_ebay_listing("https://www.ebay.com/itm/123"));
        assert!(!safe_ebay_listing(
            "https://www.ebay.com.example.org/itm/123"
        ));
        assert!(!safe_ebay_listing("file:///secret"));
    }
}
