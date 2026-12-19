use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use reqwest::{
    StatusCode, Url,
    blocking::{Client, Response},
    header::RETRY_AFTER,
};
use serde_json::Value;

use crate::model::{Config, Counts, Credentials, Identifier, Lookup, LookupError, Offer, Quota};

const BASE_URL: &str = "https://api.ebay.com";
const OAUTH_PATH: &str = "/identity/v1/oauth2/token";
const BROWSE_SEARCH_PATH: &str = "/buy/browse/v1/item_summary/search";
const BROWSE_ITEM_PATH: &str = "/buy/browse/v1/item/";
const RATE_LIMIT_PATH: &str = "/developer/analytics/v1_beta/rate_limit/";
const OAUTH_SCOPE: &str = "https://api.ebay.com/oauth/api_scope";
const MAX_RESPONSE: u64 = 8 * 1024 * 1024;

struct SessionToken {
    value: String,
    expires: Instant,
    generation: u64,
}

#[derive(Clone, Copy)]
enum Call {
    Primary,
    Fallback,
    Shipping,
}
#[derive(Default)]
struct Budget {
    maximum: Option<u64>,
    counts: Counts,
}

pub struct EbayClient {
    http: Client,
    base: Url,
    credentials: Credentials,
    marketplace_id: String,
    filter: String,
    retries: usize,
    price_limit: usize,
    shipping_limit: usize,
    cancel: Arc<AtomicBool>,
    interval: Duration,
    next_call: Mutex<Instant>,
    token: Mutex<Option<SessionToken>>,
    budget: Mutex<Budget>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn amount(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn unsigned(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn shipping(item: &Value) -> Option<f64> {
    item["shippingOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| amount(&option["shippingCost"]["value"]))
        .min_by(f64::total_cmp)
}

fn condition_id(name: &str) -> Option<&'static str> {
    match name {
        "NEW" => Some("1000"),
        "LIKE_NEW" => Some("2750"),
        "VERY_GOOD" => Some("4000"),
        "GOOD" => Some("5000"),
        "ACCEPTABLE" => Some("6000"),
        _ => None,
    }
}

fn filter(conditions: &[String], buying: &[String]) -> String {
    let condition_ids = conditions
        .iter()
        .filter_map(|c| condition_id(&c.to_ascii_uppercase()))
        .collect::<Vec<_>>()
        .join("|");
    let buying_options = buying
        .iter()
        .map(|b| b.to_ascii_uppercase())
        .filter(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_uppercase() || c == b'_'))
        .collect::<Vec<_>>()
        .join("|");
    let mut parts = Vec::with_capacity(2);
    if !condition_ids.is_empty() {
        parts.push(format!("conditionIds:{{{condition_ids}}}"));
    }
    if !buying_options.is_empty() {
        parts.push(format!("buyingOptions:{{{buying_options}}}"));
    }
    parts.join(",")
}

fn normalize_resource(text: &str) -> String {
    let mut normalized = String::new();
    let mut preceding_lower = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && preceding_lower && !normalized.ends_with('_') {
                normalized.push('_');
            }
            normalized.push(ch.to_ascii_lowercase());
            preceding_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        } else {
            if !normalized.is_empty() && !normalized.ends_with('_') {
                normalized.push('_');
            }
            preceding_lower = false;
        }
    }
    normalized.trim_end_matches('_').to_owned()
}

fn browse_priority(name: &str) -> u8 {
    match name {
        "buy_browse" => 200,
        "browse" => 190,
        "search" => 100,
        "item_summary_search" | "itemsummary_search" => 90,
        "item_summary" => 80,
        name if name.starts_with("search") && !name.contains("image") && !name.contains("bulk") => {
            70
        }
        _ => 0,
    }
}

fn quota_from_payload(payload: &Value) -> Option<Quota> {
    let mut best = None;
    let mut best_score = 0;
    for group in payload["rateLimits"].as_array()? {
        let name = group["apiName"].as_str().unwrap_or_default();
        let context = group["apiContext"].as_str().unwrap_or_default();
        if !(name.is_empty() || name.eq_ignore_ascii_case("browse"))
            || !(context.is_empty() || context.eq_ignore_ascii_case("buy"))
        {
            continue;
        }
        for resource in group["resources"].as_array().into_iter().flatten() {
            let name = resource["name"].as_str().unwrap_or_default();
            let score = browse_priority(&normalize_resource(name));
            if score > best_score {
                best = Some((name, resource));
                best_score = score;
            }
        }
    }
    let (name, resource) = best?;
    let rates = resource["rates"].as_array()?;
    let rate = rates
        .iter()
        .find(|r| unsigned(&r["timeWindow"]) == Some(86_400))
        .or_else(|| rates.first())?;
    let limit = unsigned(&rate["limit"]);
    let remaining = unsigned(&rate["remaining"]);
    let used = unsigned(&rate["count"]).or_else(|| Some(limit?.saturating_sub(remaining?)));
    Some(Quota {
        limit,
        remaining,
        used,
        reset_at: rate["reset"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        resource: name.to_owned(),
        ..Quota::default()
    })
}

fn response_json(response: Response, phase: &str) -> Result<Value, LookupError> {
    use std::io::Read;
    let mut data = Vec::new();
    response
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut data)
        .map_err(|_| api_error(format!("{phase}: could not read eBay's response.")))?;
    if data.len() as u64 > MAX_RESPONSE {
        return Err(api_error(format!(
            "{phase}: eBay's response exceeds the size limit."
        )));
    }
    serde_json::from_slice::<Value>(&data)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| api_error(format!("{phase}: eBay did not return a valid JSON object.")))
}

fn retry_delay(header: Option<&reqwest::header::HeaderValue>, backoff: f64) -> Duration {
    let delay = header
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(backoff);
    Duration::from_secs_f64(delay.clamp(0.5, 30.0))
}

fn response_error(phase: &str, response: Response) -> LookupError {
    let status = response.status();
    // Keep server-controlled strings, tokens, headers, and query details out of status/log exports.
    let code = response_json(response, phase)
        .ok()
        .and_then(|v| unsigned(&v["errors"][0]["errorId"]));
    api_error(match code {
        Some(code) => format!(
            "{phase}: eBay returned HTTP {} (error ID {code}).",
            status.as_u16()
        ),
        None => format!("{phase}: eBay returned HTTP {}.", status.as_u16()),
    })
}

struct Candidate {
    id: String,
    title: String,
    price: f64,
    currency: String,
    condition: String,
    url: String,
    summary_shipping: Option<f64>,
}

impl Candidate {
    fn parse(item: &Value) -> Option<Self> {
        let price = amount(&item["price"]["value"])?;
        let id = item["itemId"]
            .as_str()
            .filter(|s| !s.is_empty())?
            .to_owned();
        let currency = item["price"]["currency"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("USD");
        let url = item["itemWebUrl"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| item["itemHref"].as_str())
            .unwrap_or_default();
        Some(Self {
            id,
            price,
            title: string(&item["title"]),
            currency: currency.to_owned(),
            condition: string(&item["condition"]),
            url: url.to_owned(),
            summary_shipping: shipping(item),
        })
    }
}

fn api_error(message: impl Into<String>) -> LookupError {
    LookupError::Other(message.into())
}

impl EbayClient {
    pub fn new(
        config: &Config,
        credentials: Credentials,
        cancel: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        Self::with_base(config, credentials, cancel, BASE_URL)
    }

    fn with_base(
        config: &Config,
        credentials: Credentials,
        cancel: Arc<AtomicBool>,
        base: &str,
    ) -> anyhow::Result<Self> {
        if credentials.client_id.trim().is_empty() || credentials.client_secret.trim().is_empty() {
            anyhow::bail!("An eBay App ID and Cert ID are required.");
        }
        let base = Url::parse(base)?;
        let http = Client::builder()
            .timeout(Duration::from_secs(
                config.request_timeout_seconds.clamp(1, 300),
            ))
            .pool_max_idle_per_host(config.max_workers.clamp(1, 64))
            .redirect(reqwest::redirect::Policy::none());
        #[cfg(test)]
        let http = if base.host_str() == Some("127.0.0.1") {
            http.no_proxy()
        } else {
            http
        };
        let rate = if config.rate_limit_per_second.is_finite() {
            config.rate_limit_per_second.clamp(0.1, 10_000.0)
        } else {
            5.0
        };
        Ok(Self {
            http: http.build()?,
            base,
            credentials,
            cancel,
            marketplace_id: config.marketplace_id.clone(),
            filter: filter(&config.conditions, &config.buying_options),
            retries: config.max_retries.clamp(1, 10),
            price_limit: config.price_item_limit.clamp(1, 200),
            shipping_limit: config.shipping_item_limit.clamp(1, 200),
            interval: Duration::from_secs_f64(rate.recip()),
            next_call: Mutex::new(Instant::now()),
            token: Mutex::new(None),
            budget: Mutex::new(Budget::default()),
        })
    }

    fn check_cancelled(&self) -> Result<(), LookupError> {
        if self.cancel.load(Ordering::Acquire) {
            Err(LookupError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn wait_until(&self, deadline: Instant) -> Result<(), LookupError> {
        loop {
            self.check_cancelled()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            thread::sleep(remaining.min(Duration::from_millis(75)));
        }
    }

    fn pace(&self) -> Result<(), LookupError> {
        loop {
            self.check_cancelled()?;
            let deadline = {
                let mut next = lock(&self.next_call);
                let now = Instant::now();
                if now >= *next {
                    *next = now + self.interval;
                    return Ok(());
                }
                *next
            };
            self.wait_until(deadline)?;
        }
    }

    fn claim(&self, call: Call) -> Result<(), LookupError> {
        self.check_cancelled()?;
        let mut budget = lock(&self.budget);
        if budget
            .maximum
            .is_some_and(|max| budget.counts.total() >= max)
        {
            return Err(LookupError::Quota(
                "Stopped before the reserved eBay Browse API quota would be used.".to_owned(),
            ));
        }
        match call {
            Call::Primary | Call::Fallback => {
                budget.counts.search = budget.counts.search.saturating_add(1)
            }
            Call::Shipping => budget.counts.detail = budget.counts.detail.saturating_add(1),
        }
        Ok(())
    }

    fn endpoint(&self, path: &str) -> Url {
        self.base.join(path).expect("known eBay API route")
    }

    fn fetch_token(&self, generation: u64) -> Result<SessionToken, LookupError> {
        let phase = "eBay OAuth";
        let mut backoff = 1.0;
        for attempt in 0..=self.retries {
            self.pace()?;
            let response = self
                .http
                .post(self.endpoint(OAUTH_PATH))
                .basic_auth(
                    &self.credentials.client_id,
                    Some(&self.credentials.client_secret),
                )
                .form(&[("grant_type", "client_credentials"), ("scope", OAUTH_SCOPE)])
                .send();
            let response = match response {
                Ok(response) => response,
                Err(error)
                    if attempt < self.retries && (error.is_timeout() || error.is_connect()) =>
                {
                    self.wait_until(Instant::now() + retry_delay(None, backoff))?;
                    backoff = (backoff * 2.0).min(30.0);
                    continue;
                }
                Err(_) => {
                    return Err(api_error(
                        "eBay OAuth: could not connect or send the credential request.",
                    ));
                }
            };
            let status = response.status();
            if status.is_success() {
                let payload = response_json(response, phase)?;
                let value = payload["access_token"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| api_error("eBay OAuth: no access token returned."))?
                    .to_owned();
                let lifetime = unsigned(&payload["expires_in"])
                    .unwrap_or(7200)
                    .clamp(1, 86_400);
                let margin = (lifetime / 10).min(60);
                return Ok(SessionToken {
                    value,
                    generation,
                    expires: Instant::now() + Duration::from_secs(lifetime - margin),
                });
            }
            if attempt < self.retries && retryable(status) {
                let delay = retry_delay(response.headers().get(RETRY_AFTER), backoff);
                self.wait_until(Instant::now() + delay)?;
                backoff = (backoff * 2.0).min(30.0);
                continue;
            }
            return Err(response_error(phase, response));
        }
        unreachable!("bounded OAuth retry loop")
    }

    // Serialize refreshes so a group of 401s only obtains one replacement token.
    fn token(&self, rejected_generation: Option<u64>) -> Result<(String, u64), LookupError> {
        self.check_cancelled()?;
        let mut token = lock(&self.token);
        let current_usable = token.as_ref().is_some_and(|token| {
            Instant::now() < token.expires && Some(token.generation) != rejected_generation
        });
        if !current_usable {
            let generation = token.as_ref().map_or(0, |t| t.generation.wrapping_add(1));
            *token = Some(self.fetch_token(generation)?);
        }
        let token = token.as_ref().expect("OAuth token initialized");
        Ok((token.value.clone(), token.generation))
    }

    fn request(
        &self,
        url: Url,
        params: &[(&str, &str)],
        kind: Option<Call>,
        phase: &str,
    ) -> Result<Value, LookupError> {
        let mut backoff = 1.0;
        let mut retry_count = 0;
        let mut refreshed = false;
        let mut rejected = None;
        loop {
            let (token, generation) = self.token(rejected.take())?;
            self.pace()?;
            let mut request = self
                .http
                .get(url.clone())
                .bearer_auth(token)
                .header(reqwest::header::ACCEPT, "application/json")
                .query(params);
            if let Some(kind) = kind {
                request = request.header("X-EBAY-C-MARKETPLACE-ID", self.marketplace_id.as_str());
                self.claim(kind)?;
            }
            let response = match request.send() {
                Ok(response) => response,
                Err(error)
                    if retry_count < self.retries && (error.is_timeout() || error.is_connect()) =>
                {
                    self.wait_until(Instant::now() + retry_delay(None, backoff))?;
                    retry_count += 1;
                    backoff = (backoff * 2.0).min(30.0);
                    continue;
                }
                Err(_) => {
                    return Err(api_error(format!(
                        "{phase}: could not connect or send the eBay request."
                    )));
                }
            };
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED && !refreshed {
                rejected = Some(generation);
                refreshed = true;
                continue;
            }
            if retryable(status) && retry_count < self.retries {
                let delay = retry_delay(response.headers().get(RETRY_AFTER), backoff);
                self.wait_until(Instant::now() + delay)?;
                retry_count += 1;
                backoff = (backoff * 2.0).min(30.0);
                continue;
            }
            if !status.is_success() || status == StatusCode::NO_CONTENT {
                return Err(response_error(phase, response));
            }
            return response_json(response, phase);
        }
    }

    fn search(
        &self,
        parameter: &str,
        value: &str,
        limit: usize,
        kind: Call,
    ) -> Result<Vec<Candidate>, LookupError> {
        if value.trim().is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.to_string();
        let mut params: Vec<(&str, &str)> =
            vec![("sort", "price"), ("limit", &limit), (parameter, value)];
        if !self.filter.is_empty() {
            params.push(("filter", &self.filter));
        }
        let payload = self.request(
            self.endpoint(BROWSE_SEARCH_PATH),
            &params,
            Some(kind),
            "Browse search",
        )?;
        let mut candidates: Vec<_> = payload["itemSummaries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Candidate::parse)
            .collect();
        candidates.sort_by(|a, b| a.price.total_cmp(&b.price));
        Ok(candidates)
    }

    fn fetch_shipping(&self, candidate: &Candidate) -> Result<Option<f64>, LookupError> {
        let mut url = self.endpoint(BROWSE_ITEM_PATH);
        url.path_segments_mut()
            .expect("hierarchical eBay API URL")
            .pop_if_empty()
            .push(&candidate.id);
        let payload = self.request(
            url,
            &[("fieldgroups", "COMPACT")],
            Some(Call::Shipping),
            "Browse item detail",
        )?;
        Ok(shipping(&payload))
    }

    fn candidate_shipping(&self, candidate: &Candidate) -> Result<Option<f64>, LookupError> {
        match candidate.summary_shipping {
            Some(cost) => Ok(Some(cost)),
            None => self.fetch_shipping(candidate),
        }
    }
}

fn retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

impl Candidate {
    fn offer(&self, shipping_price: Option<f64>) -> Offer {
        Offer {
            title: self.title.clone(),
            condition: self.condition.clone(),
            listing_url: self.url.clone(),
            item_id: self.id.clone(),
            currency: self.currency.clone(),
            item_price: self.price,
            best_price: self.price + shipping_price.unwrap_or(0.0),
            shipping_price,
        }
    }
}

impl Lookup for EbayClient {
    fn quota(&self) -> Result<Quota, LookupError> {
        let url = self.endpoint(RATE_LIMIT_PATH);
        let mut messages = Vec::with_capacity(2);
        let filter: &[(&str, &str)] = &[("api_name", "browse"), ("api_context", "buy")];
        for (label, params) in [
            ("Filtered Analytics", filter),
            ("Unfiltered Analytics", &[][..]),
        ] {
            match self.request(url.clone(), params, None, label) {
                Ok(payload) => {
                    if let Some(quota) =
                        quota_from_payload(&payload).filter(|q| q.remaining.is_some())
                    {
                        return Ok(quota);
                    }
                    messages.push(format!(
                        "{label}: no usable shared Browse quota was returned."
                    ));
                }
                Err(LookupError::Cancelled) => return Err(LookupError::Cancelled),
                Err(error) => messages.push(error.to_string()),
            }
        }
        Err(api_error(messages.join(" ")))
    }

    fn set_budget(&self, starting: &Quota, reserve: u64) {
        let mut budget = lock(&self.budget);
        budget.maximum = starting.remaining.map(|remaining| {
            budget
                .counts
                .total()
                .saturating_add(remaining.saturating_sub(reserve))
        });
    }

    fn counts(&self) -> Counts {
        lock(&self.budget).counts
    }

    fn find(
        &self,
        id: &Identifier,
        include_shipping: bool,
        retry_unmatched: bool,
    ) -> Result<Option<Offer>, LookupError> {
        self.check_cancelled()?;
        let limit = if include_shipping {
            self.shipping_limit
        } else {
            self.price_limit
        };
        let candidates = if let Some(isbn) = id.isbn13.as_deref().filter(|s| !s.is_empty()) {
            let results = self.search("gtin", isbn, limit, Call::Primary)?;
            if results.is_empty() && retry_unmatched {
                self.search("q", isbn, limit, Call::Fallback)?
            } else {
                results
            }
        } else {
            let query = id
                .asin
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(id.query.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or(&id.original);
            self.search("q", query, limit, Call::Primary)?
        };

        let Some(first) = candidates.first() else {
            return Ok(None);
        };
        if !include_shipping {
            return Ok(Some(first.offer(None)));
        }

        // Match Python's five concurrent enrichments per identifier, retaining original price order on ties.
        let mut best: Option<Offer> = None;
        for chunk in candidates[..limit.min(candidates.len())].chunks(5) {
            thread::scope(|scope| {
                let pending: Vec<_> = chunk
                    .iter()
                    .map(|candidate| {
                        (
                            candidate,
                            scope.spawn(move || self.candidate_shipping(candidate)),
                        )
                    })
                    .collect();
                for (candidate, task) in pending {
                    match task
                        .join()
                        .unwrap_or_else(|_| Err(api_error("Browse shipping worker failed.")))
                    {
                        Ok(cost) => {
                            let offer = candidate.offer(cost);
                            if best
                                .as_ref()
                                .is_none_or(|current| offer.best_price < current.best_price)
                            {
                                best = Some(offer);
                            }
                        }
                        Err(error @ (LookupError::Quota(_) | LookupError::Cancelled)) => {
                            return Err(error);
                        }
                        Err(LookupError::Other(_)) => {}
                    }
                }
                Ok(())
            })?;
        }
        // If every detail failed for a transient/non-quota reason, match the existing price-only fallback.
        Ok(Some(best.unwrap_or_else(|| first.offer(None))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    // Real loopback HTTP: verify encoded parameters and charged requests, no eBay calls.
    fn mock(responses: Vec<(u16, Value)>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(e) => panic!("mock did not receive the expected request: {e}"),
                    }
                };
                // Winsock inherits the listener's nonblocking mode on accept.
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line);
                }
                let len = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .map(|(_, v)| v.trim().parse().unwrap())
                    .unwrap_or(0);
                let mut body_bytes = vec![0; len];
                reader.read_exact(&mut body_bytes).unwrap();
                requests.push(format!(
                    "{headers}\n{}",
                    String::from_utf8(body_bytes).unwrap()
                ));
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).unwrap();
                // Deliver a complete response before the test server drops its socket.
                socket.shutdown(std::net::Shutdown::Write).unwrap();
            }
            requests
        });
        (base, handle)
    }

    #[test]
    fn shared_daily_rate_wins_over_bulk_and_short_window() {
        let payload = json!({"rateLimits":[
            {"apiName":"browse","apiContext":"buy","resources":[
                {"name":"buy.browse.item.bulk","rates":[{"timeWindow":86400,"remaining":900}]},
                {"name":"search","rates":[{"timeWindow":86400,"remaining":800}]},
                {"name":"buy.browse","rates":[{"timeWindow":300,"remaining":2},
                    {"timeWindow":"86400","limit":100,"remaining":29,"reset":"tomorrow"}]}
            ]}
        ]});
        let quota = quota_from_payload(&payload).unwrap();
        assert_eq!(quota.remaining, Some(29));
        assert_eq!(quota.used, Some(71));
    }

    #[test]
    fn bulk_or_image_only_does_not_unlock_quota() {
        let payload = json!({"rateLimits":[{"apiName":"browse","apiContext":"buy",
            "resources":[{"name":"getItems","rates":[{"remaining":1000}]},
                         {"name":"searchByImage","rates":[{"remaining":1000}]}]}]});
        assert!(quota_from_payload(&payload).is_none());
    }

    #[test]
    fn shipping_money_ignores_invalid_values_and_uses_cheapest_option() {
        assert_eq!(
            shipping(&json!({"shippingOptions":[{"shippingCost":{"value":"NaN"}},
            {"shippingCost":{"value":"9.00"}},{"shippingCost":{"value":0}}]})),
            Some(0.0)
        );
    }

    fn client_at(base: &str) -> EbayClient {
        let config = Config {
            rate_limit_per_second: 10_000.0,
            ..Config::default()
        };
        EbayClient::with_base(
            &config,
            Credentials {
                client_id: "test-app".to_owned(),
                client_secret: "test-secret".to_owned(),
            },
            Arc::new(AtomicBool::new(false)),
            base,
        )
        .unwrap()
    }

    #[test]
    fn gtin_fallback_and_compact_detail_share_the_reserve() {
        let (base, server) = mock(vec![
            (200, json!({"access_token":"demo-token","expires_in":3600})),
            (200, json!({"itemSummaries":[]})),
            (
                200,
                json!({"itemSummaries":[
                    {"itemId":"cheap","title":"Lowest sticker price","price":{"value":"1.00","currency":"USD"}},
                    {"itemId":"v1|123|0","title":"Lowest delivered","price":{"value":"2.00","currency":"USD"},"shippingOptions":[{"shippingCost":{"value":"1.00"}}]}
                ]}),
            ),
            (
                200,
                json!({"shippingOptions":[{"shippingCost":{"value":"7.00"}}]}),
            ),
        ]);
        let client = client_at(&base);
        client.set_budget(
            &Quota {
                remaining: Some(4),
                ..Quota::default()
            },
            1,
        );
        let id = Identifier {
            isbn13: Some("9781234567890".to_owned()),
            ..Identifier::default()
        };
        let result = client.find(&id, true, true).unwrap().unwrap();
        assert_eq!(result.title, "Lowest delivered");
        assert_eq!(result.best_price, 3.0);
        assert_eq!(result.shipping_price, Some(1.0));
        assert_eq!(
            client.counts(),
            Counts {
                search: 2,
                detail: 1
            }
        );
        assert!(matches!(
            client.find(&id, false, false),
            Err(LookupError::Quota(_))
        ));
        let requests = server.join().unwrap();
        assert!(requests[0].contains("grant_type=client_credentials"));
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: basic ")
        );
        assert!(requests[1].contains("gtin=9781234567890"));
        assert!(requests[1].contains("filter=conditionIds%3A%7B1000%7C2750%7C4000%7C5000%7D"));
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("x-ebay-c-marketplace-id: ebay_us")
        );
        assert!(requests[2].contains("q=9781234567890"));
        assert!(requests[3].contains("/item/cheap?fieldgroups=COMPACT"));
    }

    #[test]
    fn unauthorized_browse_retries_with_a_fresh_oauth_token_and_counts_both_attempts() {
        let (base, server) = mock(vec![
            (200, json!({"access_token":"demo-old"})),
            (401, json!({"errors":[{"errorId":9}]})),
            (200, json!({"access_token":"demo-new"})),
            (200, json!({"itemSummaries":[]})),
        ]);
        let client = client_at(&base);
        let id = Identifier {
            asin: Some("B123456789".to_owned()),
            ..Identifier::default()
        };
        assert!(client.find(&id, false, false).unwrap().is_none());
        assert_eq!(
            client.counts(),
            Counts {
                search: 2,
                detail: 0
            }
        );
        let requests = server.join().unwrap();
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer demo-old")
        );
        assert!(
            requests[3]
                .to_ascii_lowercase()
                .contains("authorization: bearer demo-new")
        );
    }

    #[test]
    fn filtered_quota_with_only_bulk_falls_back_and_does_not_consume_browse_calls() {
        let (base, server) = mock(vec![
            (200, json!({"access_token":"demo-token"})),
            (
                200,
                json!({"rateLimits":[{"resources":[{"name":"buy.browse.item.bulk","rates":[{"remaining":999}]}]}]}),
            ),
            (
                200,
                json!({"rateLimits":[{"apiContext":"buy","apiName":"browse","resources":[
                    {"name":"buy.browse","rates":[{"timeWindow":86400,"remaining":12}]}
                ]}]}),
            ),
        ]);
        let client = client_at(&base);
        assert_eq!(client.quota().unwrap().remaining, Some(12));
        assert_eq!(client.counts().total(), 0);
        let requests = server.join().unwrap();
        assert!(requests[1].contains("api_name=browse&api_context=buy"));
        assert!(!requests[2].contains("api_name"));
    }

    #[test]
    fn simultaneous_reservations_cannot_exceed_shared_budget() {
        use std::sync::Barrier;
        let client = client_at(BASE_URL);
        client.set_budget(
            &Quota {
                remaining: Some(5),
                ..Quota::default()
            },
            2,
        );
        let gate = Barrier::new(8);
        let accepted = thread::scope(|scope| {
            let pending: Vec<_> = (0..8)
                .map(|i| {
                    let client = &client;
                    let gate = &gate;
                    scope.spawn(move || {
                        gate.wait();
                        client
                            .claim(if i % 2 == 0 {
                                Call::Primary
                            } else {
                                Call::Shipping
                            })
                            .is_ok()
                    })
                })
                .collect();
            pending
                .into_iter()
                .map(|task| task.join().unwrap())
                .filter(|ok| *ok)
                .count()
        });
        assert_eq!(accepted, 3);
        assert_eq!(client.counts().total(), 3);
    }

    #[test]
    fn error_diagnostics_do_not_show_token_credential_or_returned_text() {
        let (base, server) = mock(vec![
            (200, json!({"access_token":"demo-token"})),
            (
                400,
                json!({"errors":[{"errorId":42,"longMessage":"Bearer demo-token test-secret purchase detail"}]}),
            ),
        ]);
        let client = client_at(&base);
        let id = Identifier {
            original: "test identifier".to_owned(),
            ..Identifier::default()
        };
        let message = client.find(&id, false, false).unwrap_err().to_string();
        assert_eq!(
            message,
            "Browse search: eBay returned HTTP 400 (error ID 42)."
        );
        server.join().unwrap();
    }

    #[test]
    fn retryable_browse_response_consumes_a_slot_before_retrying() {
        let (base, server) = mock(vec![
            (200, json!({"access_token":"demo-token"})),
            (503, json!({"errors":[{"errorId":100}]})),
        ]);
        let client = client_at(&base);
        client.set_budget(
            &Quota {
                remaining: Some(1),
                ..Quota::default()
            },
            0,
        );
        let id = Identifier {
            original: "test identifier".to_owned(),
            ..Identifier::default()
        };
        let result = client.find(&id, false, false);
        assert!(matches!(result, Err(LookupError::Quota(_))), "{result:?}");
        assert_eq!(client.counts().search, 1);
        server.join().unwrap();
    }
}
