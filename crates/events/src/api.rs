//! Shared event model and compile-time source orchestration.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
#[cfg(feature = "native")]
use anyhow::{Context, bail};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

/// Transport abstraction so the same LCSD client runs on native (`reqwest`)
/// and `wasm32-unknown-unknown` (Cloudflare Workers `Fetch`).
#[async_trait]
pub trait HttpBackend: Send + Sync {
    async fn get_text(&self, url: &str) -> Result<String>;
}

#[cfg(feature = "native")]
struct ReqwestBackend {
    http: reqwest::Client,
}

#[cfg(feature = "native")]
#[async_trait]
impl HttpBackend for ReqwestBackend {
    async fn get_text(&self, url: &str) -> Result<String> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("requesting {url}"))?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            bail!("{url} returned HTTP {status}");
        }
        Ok(body)
    }
}

/// One event from any source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    /// Source slug, for example `lcsd`, `popticket` or `taikwun`.
    #[serde(default)]
    pub source: String,
    pub title_en: String,
    pub title_zh: String,
    pub category: String,
    pub subcategory: String,
    pub venue_id: String,
    pub venue: String,
    /// Exact performance dates, or the published start and end dates.
    pub dates: Vec<NaiveDate>,
    /// First date on or after today, when there is one.
    pub next_date: Option<NaiveDate>,
    /// Human-readable date text as published.
    pub date_text: String,
    /// Running time or duration text as published.
    pub duration: String,
    pub price: String,
    pub age_limit: String,
    pub description: String,
    pub url: Option<String>,
    pub presenter: String,
    pub enquiry: String,
}

impl Event {
    pub fn date_summary(&self) -> String {
        if self.dates.is_empty() {
            return self.date_text.clone();
        }
        let first = self
            .dates
            .first()
            .map(|date| date.to_string())
            .unwrap_or_default();
        let last = self
            .dates
            .last()
            .map(|date| date.to_string())
            .unwrap_or_default();
        if first == last {
            first
        } else {
            format!("{first} to {last} ({} dates)", self.dates.len())
        }
    }
}

/// A venue in the LCSD lookup file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Venue {
    pub id: String,
    pub name_en: String,
    pub name_zh: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
}

/// Filter for an event listing.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub venue: Option<String>,
    pub query: Option<String>,
    pub sources: Vec<String>,
    pub free_only: bool,
    pub limit: usize,
}

/// Loaded events, venues and non-fatal source failures.
pub struct Index {
    pub events: Vec<Event>,
    pub venues: Vec<Venue>,
    pub warnings: Vec<String>,
}

/// HTTP client shared by every enabled source.
pub struct Client {
    // Read by sources that are compiled in; an empty source set does not use it.
    #[allow(dead_code)]
    http: Arc<dyn HttpBackend>,
    #[cfg(feature = "native")]
    #[allow(dead_code)]
    reqwest: Option<reqwest::Client>,
    #[allow(dead_code)]
    cache: Mutex<HashMap<String, (DateTime<Utc>, String)>>,
}

impl Client {
    pub fn with_backend(http: Arc<dyn HttpBackend>) -> Self {
        Self {
            http,
            #[cfg(feature = "native")]
            reqwest: None,
            cache: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(feature = "native")]
    pub fn new() -> Result<Self> {
        let builder = reqwest::Client::builder()
            .user_agent(concat!(
                "hongkong-events-skill/",
                env!("CARGO_PKG_VERSION"),
                " (+https://github.com/hongkong-ai-labs/hongkong-events-skill)"
            ))
            .cookie_store(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(40));
        let builder = crate::proxy::apply_proxy(builder).map_err(anyhow::Error::msg)?;
        let reqwest = builder.build()?;
        let backend = Arc::new(ReqwestBackend {
            http: reqwest.clone(),
        });
        Ok(Self {
            http: backend,
            reqwest: Some(reqwest),
            cache: Mutex::new(HashMap::new()),
        })
    }

    #[allow(dead_code)]
    pub(crate) async fn get_text(&self, url: &str) -> Result<String> {
        let now = Utc::now();
        if let Some((at, body)) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(url)
            .cloned()
            && (now - at)
                .to_std()
                .is_ok_and(|elapsed| elapsed < Duration::from_secs(600))
        {
            return Ok(body);
        }
        let body = self.http.get_text(url).await?;
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url.to_string(), (Utc::now(), body.clone()));
        Ok(body)
    }

    /// Load every compiled-in source. `days` is the requested listing window
    /// and lets paginated sources avoid fetching their full archive; zero
    /// means all available dates.
    pub async fn load(&self, days: i64) -> Result<Index> {
        let _ = days;
        let mut events: Vec<Event> = Vec::new();
        // Mutated only when the matching source feature is compiled in.
        #[allow(unused_mut)]
        let mut venues: Vec<Venue> = Vec::new();
        #[allow(unused_mut)]
        let mut warnings: Vec<String> = Vec::new();

        #[cfg(feature = "source-lcsd")]
        match crate::sources::lcsd::load(self).await {
            Ok((mut source_events, source_venues)) => {
                events.append(&mut source_events);
                venues = source_venues;
            }
            Err(error) => warnings.push(format!("lcsd: {error:#}")),
        }

        #[cfg(all(feature = "native", feature = "source-popticket"))]
        if let Some(http) = &self.reqwest {
            match crate::sources::popticket::load(http, days).await {
                Ok(mut source_events) => events.append(&mut source_events),
                Err(error) => warnings.push(format!("popticket: {error:#}")),
            }
        }

        #[cfg(all(feature = "native", feature = "source-partner"))]
        if let Some(http) = &self.reqwest {
            match crate::sources::partner::load(http).await {
                Ok(mut source_events) => events.append(&mut source_events),
                Err(error) => warnings.push(format!("partner: {error:#}")),
            }
        }

        #[cfg(all(feature = "native", feature = "source-taikwun"))]
        if let Some(http) = &self.reqwest {
            match crate::sources::venues::taikwun::load(http).await {
                Ok(mut source_events) => events.append(&mut source_events),
                Err(error) => warnings.push(format!("taikwun: {error:#}")),
            }
        }

        #[cfg(all(feature = "native", feature = "source-awe"))]
        if let Some(http) = &self.reqwest {
            match crate::sources::venues::awe::load(http).await {
                Ok(mut source_events) => events.append(&mut source_events),
                Err(error) => warnings.push(format!("awe: {error:#}")),
            }
        }

        #[cfg(all(feature = "native", feature = "source-mplus"))]
        if let Some(http) = &self.reqwest {
            match crate::sources::venues::mplus::load(http).await {
                Ok(mut source_events) => events.append(&mut source_events),
                Err(error) => warnings.push(format!("mplus: {error:#}")),
            }
        }

        #[cfg(all(feature = "native", feature = "source-livenation"))]
        if let Some(http) = &self.reqwest {
            match crate::sources::venues::livenation::load(http).await {
                Ok(mut source_events) => events.append(&mut source_events),
                Err(error) => warnings.push(format!("livenation: {error:#}")),
            }
        }

        if events.is_empty() && !warnings.is_empty() {
            anyhow::bail!(
                "every enabled event source failed:\n{}",
                warnings.join("\n")
            );
        }

        events.sort_by(|left, right| {
            left.next_date
                .cmp(&right.next_date)
                .then_with(|| left.title_en.cmp(&right.title_en))
        });
        Ok(Index {
            events,
            venues,
            warnings,
        })
    }

    pub fn sources() -> Vec<crate::sources::SourceInfo> {
        crate::sources::available()
    }
}

#[cfg(feature = "source-lcsd")]
pub(crate) fn clean(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(feature = "source-lcsd")]
pub(crate) fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Current date in Hong Kong (UTC+8).
pub fn hong_kong_today() -> NaiveDate {
    let offset = chrono::FixedOffset::east_opt(8 * 3600).expect("valid offset");
    Utc::now().with_timezone(&offset).date_naive()
}

/// Apply a filter, preserving sort order and truncating to `limit`.
pub fn filter_events(events: &[Event], filter: &Filter) -> Vec<Event> {
    let query = filter.query.as_ref().map(|value| value.to_lowercase());
    let venue = filter.venue.as_ref().map(|value| value.to_lowercase());
    let mut out: Vec<Event> = events
        .iter()
        .filter(|event| {
            if let Some(from) = filter.from
                && !event.dates.is_empty()
                && event.dates.iter().all(|date| *date < from)
            {
                return false;
            }
            if let Some(to) = filter.to
                && !event.dates.is_empty()
                && event.dates.iter().all(|date| *date > to)
            {
                return false;
            }
            if filter.from.is_some() && event.dates.is_empty() {
                return false;
            }
            if let Some(venue) = &venue
                && !event.venue.to_lowercase().contains(venue)
            {
                return false;
            }
            if !filter.sources.is_empty() && !filter.sources.contains(&event.source) {
                return false;
            }
            if let Some(query) = &query {
                let haystack = format!(
                    "{} {} {} {}",
                    event.title_en, event.title_zh, event.description, event.presenter
                )
                .to_lowercase();
                if !haystack.contains(query) {
                    return false;
                }
            }
            !(filter.free_only
                && !event.price.to_lowercase().contains("free")
                && !event.price.trim().is_empty())
        })
        .cloned()
        .collect();
    if filter.limit > 0 {
        out.truncate(filter.limit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Event {
        Event {
            id: "1".into(),
            source: "lcsd".into(),
            title_en: "Jazz Night".into(),
            title_zh: "爵士夜".into(),
            category: "inc4".into(),
            subcategory: "inc4sc1".into(),
            venue_id: "100".into(),
            venue: "Tai Po".into(),
            dates: vec![NaiveDate::from_ymd_opt(2026, 12, 19).unwrap()],
            next_date: Some(NaiveDate::from_ymd_opt(2026, 12, 19).unwrap()),
            date_text: "19/12/2026".into(),
            duration: "1 hour".into(),
            price: "Free".into(),
            age_limit: String::new(),
            description: "Live jazz".into(),
            url: None,
            presenter: "LCSD".into(),
            enquiry: String::new(),
        }
    }

    #[test]
    fn filters_by_query_free_and_source() {
        let events = vec![sample()];
        let filtered = filter_events(
            &events,
            &Filter {
                query: Some("jazz".into()),
                sources: vec!["lcsd".into()],
                free_only: true,
                limit: 10,
                ..Filter::default()
            },
        );
        assert_eq!(filtered.len(), 1);
        let none = filter_events(
            &events,
            &Filter {
                query: Some("opera".into()),
                ..Filter::default()
            },
        );
        assert!(none.is_empty());
        let wrong_source = filter_events(
            &events,
            &Filter {
                sources: vec!["popticket".into()],
                ..Filter::default()
            },
        );
        assert!(wrong_source.is_empty());
    }

    fn event(id: &str, title: &str, venue: &str, price: &str, dates: Vec<NaiveDate>) -> Event {
        Event {
            id: id.to_string(),
            source: "lcsd".to_string(),
            title_en: title.to_string(),
            title_zh: String::new(),
            category: "inc4".to_string(),
            subcategory: "inc4sc1".to_string(),
            venue_id: "100".to_string(),
            venue: venue.to_string(),
            next_date: dates.first().copied(),
            dates,
            date_text: String::new(),
            duration: String::new(),
            price: price.to_string(),
            age_limit: String::new(),
            description: String::new(),
            url: None,
            presenter: String::new(),
            enquiry: String::new(),
        }
    }

    #[test]
    fn date_summary_handles_empty_single_and_range() {
        let mut empty = event("1", "Show", "Tai Po", "", Vec::new());
        empty.date_text = "19/12/2026 (Sat)".to_string();
        assert_eq!(empty.date_summary(), "19/12/2026 (Sat)");

        let single = event(
            "1",
            "Show",
            "Tai Po",
            "",
            vec![NaiveDate::from_ymd_opt(2026, 12, 19).unwrap()],
        );
        assert_eq!(single.date_summary(), "2026-12-19");

        let range = event(
            "1",
            "Show",
            "Tai Po",
            "",
            vec![
                NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
                NaiveDate::from_ymd_opt(2026, 12, 20).unwrap(),
            ],
        );
        assert_eq!(range.date_summary(), "2026-12-19 to 2026-12-20 (2 dates)");
    }

    #[cfg(feature = "source-lcsd")]
    #[test]
    fn dates_from_text_ignores_invalid_tokens() {
        let dates = crate::sources::lcsd::dates_from_text(
            "19/12/2026 (Sat) 19:30\n20/12/2026 (Sun) 15:00\n31/02/2026\nnot a date",
        );
        assert_eq!(
            dates,
            vec![
                NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
                NaiveDate::from_ymd_opt(2026, 12, 20).unwrap(),
            ]
        );
        assert!(crate::sources::lcsd::dates_from_text("").is_empty());
    }

    #[test]
    fn filters_by_date_window_venue_and_limit() {
        let december = event(
            "1",
            "Jazz Night",
            "Tai Po Civic Centre",
            "$200",
            vec![NaiveDate::from_ymd_opt(2026, 12, 19).unwrap()],
        );
        let january = event(
            "2",
            "Opera Gala",
            "Hong Kong Cultural Centre",
            "$400",
            vec![NaiveDate::from_ymd_opt(2027, 1, 5).unwrap()],
        );
        let undated = event("3", "Exhibition", "Tai Po", "Free", Vec::new());
        let events = vec![december, january, undated];

        let after = filter_events(
            &events,
            &Filter {
                from: Some(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap()),
                ..Filter::default()
            },
        );
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, "2");

        let before = filter_events(
            &events,
            &Filter {
                to: Some(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()),
                ..Filter::default()
            },
        );
        assert_eq!(before.len(), 2);

        let tai_po = filter_events(
            &events,
            &Filter {
                venue: Some("TAI PO".to_string()),
                ..Filter::default()
            },
        );
        assert_eq!(tai_po.len(), 2);

        let limited = filter_events(
            &events,
            &Filter {
                limit: 1,
                ..Filter::default()
            },
        );
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn free_only_treats_an_empty_price_as_free() {
        let free = event("1", "Free Show", "Tai Po", "Free", Vec::new());
        let priced = event("2", "Paid Show", "Tai Po", "$200", Vec::new());
        let unstated = event("3", "Unstated Show", "Tai Po", "", Vec::new());

        let filtered = filter_events(
            &[free, priced, unstated],
            &Filter {
                free_only: true,
                ..Filter::default()
            },
        );
        let ids: Vec<&str> = filtered.iter().map(|event| event.id.as_str()).collect();
        assert_eq!(ids, vec!["1", "3"]);
    }

    #[test]
    fn non_empty_trims_and_rejects_blank_values() {
        assert_eq!(
            non_empty("  https://example.test  ").as_deref(),
            Some("https://example.test")
        );
        assert_eq!(non_empty("   "), None);
        assert_eq!(non_empty(""), None);
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn recovers_from_poisoned_cache_mutex() {
        let client = Arc::new(Client::new().unwrap());
        let poison = client.clone();
        let _ = std::thread::spawn(move || {
            let mut guard = poison.cache.lock().unwrap();
            guard.insert(
                "http://127.0.0.1:1/unused".into(),
                (Utc::now(), "cached-events".into()),
            );
            panic!("intentional poison");
        })
        .join();
        assert!(client.cache.is_poisoned());
        let body = client.get_text("http://127.0.0.1:1/unused").await.unwrap();
        assert_eq!(body, "cached-events");
    }
}
