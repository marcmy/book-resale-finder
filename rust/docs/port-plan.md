# Native Windows preview: design and validation

Add a Rust implementation alongside the existing Python desktop app and leave its release path intact. Keep native Windows UI and the current eBay OAuth, Browse and Developer Analytics calls. A Rust engine behind a Python UI was considered but would retain both runtimes.

- Model and settings: existing relative-file defaults and preference schema, read existing Windows credentials without modifying them, write Rust credentials separately. Never log credentials.
- File and scan modules: case-insensitive Keepa ASIN input, ISBN/ASIN normalization, bounded parallel lookups, deduplication with original row order, five exact output columns in CSV and XLSX, partial export on quota stop.
- eBay client: same search filters, optional broader ISBN retry and shipping enrichment, real per-attempt rate/quota accounting; dependency-injected fixture tests, no production credentials in CI.
- UI: select a file and output mode, show estimates/progress/call counts and quota, cancel, manage credentials, show and open outputs. Build a Windows preview artifact; verify opening and running a fixture scan before recommending Doug switch.
- Keep the current app and main branch unchanged until review and a small live comparison. Draft PR is not a production release.
