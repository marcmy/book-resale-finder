use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub input_csv: PathBuf,
    pub output_dir: PathBuf,
    pub output_prefix: String,
    pub marketplace_id: String,
    pub conditions: Vec<String>,
    pub buying_options: Vec<String>,
    pub max_workers: usize,
    pub rate_limit_per_second: f64,
    pub include_shipping: bool,
    pub shipping_item_limit: usize,
    pub price_item_limit: usize,
    pub fallback_to_search: bool,
    pub output_format: OutputFormat,
    pub quota_reserve: u64,
    pub request_timeout_seconds: u64,
    pub max_retries: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            input_csv: "masterlist.csv".into(),
            output_dir: "output".into(),
            output_prefix: "book_resale_results".into(),
            marketplace_id: "EBAY_US".into(),
            conditions: ["NEW", "LIKE_NEW", "VERY_GOOD", "GOOD"]
                .map(String::from)
                .to_vec(),
            buying_options: ["FIXED_PRICE", "AUCTION"].map(String::from).to_vec(),
            max_workers: 10,
            rate_limit_per_second: 5.0,
            include_shipping: false,
            shipping_item_limit: 3,
            price_item_limit: 10,
            fallback_to_search: true,
            output_format: OutputFormat::Csv,
            quota_reserve: 100,
            request_timeout_seconds: 30,
            max_retries: 3,
        }
    }
}
#[derive(Clone)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Csv,
    Xlsx,
    Both,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identifier {
    pub original: String,
    pub isbn13: Option<String>,
    pub asin: Option<String>,
    pub query: Option<String>,
}
impl Identifier {
    pub fn primary(&self) -> &str {
        self.isbn13
            .as_deref()
            .or(self.asin.as_deref())
            .or(self.query.as_deref())
            .unwrap_or(&self.original)
    }
}
#[derive(Debug, Clone, Default)]
pub struct Offer {
    pub title: String,
    pub best_price: f64,
    pub condition: String,
    pub listing_url: String,
    pub item_id: String,
    pub currency: String,
    pub item_price: f64,
    pub shipping_price: Option<f64>,
}
#[derive(Debug, Clone, Default)]
pub struct ResultRow {
    pub asin: String,
    pub offer: Option<Offer>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Quota {
    pub limit: Option<u64>,
    pub used: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_at: Option<String>,
    pub resource: String,
    pub estimated: bool,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub search: u64,
    pub detail: u64,
}
impl Counts {
    pub fn total(self) -> u64 {
        self.search.saturating_add(self.detail)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupError {
    Quota(String),
    Cancelled,
    Other(String),
}
impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quota(s) | Self::Other(s) => f.write_str(s),
            Self::Cancelled => f.write_str("Scan cancelled"),
        }
    }
}
impl std::error::Error for LookupError {}
pub trait Lookup: Send + Sync {
    fn quota(&self) -> Result<Quota, LookupError>;
    fn set_budget(&self, starting: &Quota, reserve: u64);
    fn counts(&self) -> Counts;
    fn find(
        &self,
        id: &Identifier,
        include_shipping: bool,
        retry_unmatched: bool,
    ) -> Result<Option<Offer>, LookupError>;
}
#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub input_file: PathBuf,
    pub output_dir: PathBuf,
    pub include_shipping: bool,
    pub retry_unmatched: bool,
    pub output_format: OutputFormat,
    pub quota_reserve: u64,
}
#[derive(Debug, Clone, Default)]
pub struct Estimate {
    pub total_identifiers: usize,
    pub unique_identifiers: usize,
    pub isbn_identifiers: usize,
    pub search_min: usize,
    pub search_max: usize,
    pub item_detail_max: usize,
}
impl Estimate {
    pub fn total_max(&self) -> usize {
        self.search_max.saturating_add(self.item_detail_max)
    }
}
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub completed: usize,
    pub total: usize,
    pub current_identifier: String,
    pub found: usize,
    pub failed: usize,
    pub status: String,
    pub counts: Counts,
}
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub total_identifiers: usize,
    pub unique_identifiers: usize,
    pub found: usize,
    pub no_match: usize,
    pub failed: usize,
    pub skipped: usize,
    pub counts: Counts,
    pub output_files: Vec<PathBuf>,
    pub quota: Quota,
    pub stopped_for_quota: bool,
    pub elapsed_seconds: f64,
    pub warnings: Vec<String>,
}
