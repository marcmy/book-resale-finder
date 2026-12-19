# Ebay Deal Finder for Windows (Rust preview)

This is a preview alongside the Python app, not a replacement release. No Python or WebView is required. Download the **EbayDealFinder-Rust-Windows-preview** artifact from the Rust finder preview CI job, extract it, and launch EbayDealFinder.exe. Place a copy of your CSV beside the executable or choose it with **Browse**.

The preview uses the same case-insensitive ASIN column, ISBN conversion, keyword fallback, optional shipping lookups, output ordering, and shared eBay Browse quota as the Python finder. CSV, XLSX, and Both continue to use ASIN, TITLE, LOWEST, CONDITION, LISTING. Missing or quota-skipped rows keep their identifier with blank result cells. CSV protects formula-sensitive text; plain values and numeric prices remain spreadsheet-compatible. A quota stop writes partial results; cancellation does not write output.

On Windows it can read the existing Python app's Credential Manager entries. Keys saved through the preview go into a separate Windows Credential Manager entry. The Credentials dialog confirms the save and reports whether credentials are available; the input fields stay blank unless you enter replacements. A scan validates the keys with eBay. It can also use existing executable-adjacent config.yaml and .env or EBAY_CLIENT_ID and EBAY_CLIENT_SECRET. Do not bundle keys with a portable ZIP. The preview reads Python preferences if no preview preferences exist; writes go to a separate settings-rust.json.

The app uses OAuth client credentials, REST Browse search and individual item detail, and Developer Analytics for application quota. None are on eBay's June 2027 retirement list. The new App Insights API is not required for this port.

## Build and validate

From this directory:

    cargo test --locked
    cargo build --release --locked
    cargo run --locked -- --self-test ./offline-fixture-output

The fixture exercises the scanner and both export writers without contacting eBay. On Windows, the first launch with real production keys should use a small book list that includes an ISBN-10/ISBN-13 duplicate, an unmatched book, and at least one shipping detail fallback. Compare the two exports and request counts with Python before switching. Production credentials and live quotas are not tested by CI.
