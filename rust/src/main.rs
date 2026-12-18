#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod gui;

use anyhow::{Context, Result};
use book_resale_finder::model::*;
use std::{path::Path, sync::atomic::AtomicBool};

struct Fixture;
impl Lookup for Fixture {
    fn quota(&self) -> Result<Quota, LookupError> {
        Ok(Quota {
            remaining: Some(1000),
            resource: "buy.browse".into(),
            ..Quota::default()
        })
    }
    fn set_budget(&self, _: &Quota, _: u64) {}
    fn counts(&self) -> Counts {
        Counts {
            search: 2,
            detail: 0,
        }
    }
    fn find(&self, id: &Identifier, _: bool, _: bool) -> Result<Option<Offer>, LookupError> {
        Ok(id.isbn13.as_ref().map(|_| Offer {
            title: "Fixture book".into(),
            best_price: 12.5,
            item_price: 12.5,
            condition: "Good".into(),
            listing_url: "https://www.ebay.com/itm/123456".into(),
            currency: "USD".into(),
            ..Offer::default()
        }))
    }
}

fn self_test(directory: &Path) -> Result<()> {
    std::fs::create_dir_all(directory)?;
    let input_file = directory.join("fixture-input.csv");
    // Don't overwrite anything if someone runs the fixture check in an existing directory.
    let mut input = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&input_file)?;
    std::io::Write::write_all(&mut input, b"ASIN\n0306406152\n9780306406157\nB000HCWBCG\n")?;
    drop(input);
    let config = Config {
        output_prefix: "fixture-result".into(),
        ..Config::default()
    };
    let options = ScanOptions {
        input_file,
        output_dir: directory.to_owned(),
        include_shipping: false,
        retry_unmatched: true,
        output_format: OutputFormat::Both,
        quota_reserve: 100,
    };
    let estimate = book_resale_finder::files::estimate(&options.input_file, true, false, 3)?;
    anyhow::ensure!(
        estimate.unique_identifiers == 2,
        "ISBN deduplication did not match the fixture"
    );
    let result = book_resale_finder::scan::scan(
        &config,
        &options,
        &Fixture,
        &AtomicBool::new(false),
        |_| {},
    )?;
    anyhow::ensure!(
        result.found == 2 && result.no_match == 1 && result.output_files.len() == 2,
        "Fixture summary did not match"
    );
    let csv = result
        .output_files
        .iter()
        .find(|file| file.extension().is_some_and(|e| e == "csv"))
        .context("CSV missing")?;
    let xlsx = result
        .output_files
        .iter()
        .find(|file| file.extension().is_some_and(|e| e == "xlsx"))
        .context("XLSX missing")?;
    let contents = std::fs::read_to_string(csv)?;
    anyhow::ensure!(
        contents
            .trim_start_matches('\u{feff}')
            .starts_with("ASIN,TITLE,LOWEST,CONDITION,LISTING")
            && contents
                .lines()
                .any(|line| line.starts_with("B000HCWBCG,,,,")),
        "CSV contract changed"
    );
    anyhow::ensure!(
        std::fs::read(xlsx)?.starts_with(b"PK"),
        "XLSX file is not a workbook archive"
    );
    std::fs::write(
        directory.join("passed.txt"),
        "Offline scan passed. No eBay calls were made.\n",
    )?;
    Ok(())
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(|v| v.to_str()) {
        Some("--self-test") => self_test(&std::path::PathBuf::from(
            args.next().context("Provide an output directory")?,
        )),
        #[cfg(windows)]
        Some("--smoke-window") => gui::run_smoke(),
        #[cfg(windows)]
        None => gui::run(),
        _ => {
            anyhow::bail!("Use the Windows desktop app or pass --self-test <new-output-directory>")
        }
    }
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error:#}");
        #[cfg(windows)]
        if std::env::args_os().len() == 1 {
            use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
            let text: Vec<_> = format!("{error:#}").encode_utf16().chain([0]).collect();
            let caption: Vec<_> = "Book Resale Finder".encode_utf16().chain([0]).collect();
            // This handles launch failures only, after the native UI could not open.
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    caption.as_ptr(),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
        std::process::exit(1);
    }
}
