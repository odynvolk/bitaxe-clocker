use crate::price_providers::{parse_latest_price, parse_price_data, PriceError, PriceProvider};
use reqwest::Client;
use reqwest::StatusCode;
use serde::Deserialize;
use std::future::Future;
use std::pin::Pin;

/// Configuration for the ElPrisetJustNu provider.
#[derive(Debug, Deserialize, Clone)]
pub struct ElPrisetJustNuConfig {
    pub price_zone: String,
}

/// Price provider implementation for elpriset-just-nu.se.
pub struct ElPrisetJustNuProvider {
    config: ElPrisetJustNuConfig,
    /// Returned when neither today's nor yesterday's file yields a usable price, so a
    /// pricing outage degrades to a configured frequency instead of stalling the loop:
    /// today non-OK, then yesterday's latest known price, then this default. A host that
    /// is genuinely unreachable does *not* use this - that fails at request time and
    /// propagates `PriceError::Network`.
    fallback_price: f64,
    base_url: String,
}

impl ElPrisetJustNuProvider {
    pub fn new(config: ElPrisetJustNuConfig, fallback_price: f64) -> Self {
        Self {
            config,
            fallback_price,
            base_url: "https://www.elprisetjustnu.se/api/v1/prices".to_string(),
        }
    }

    #[cfg(test)]
    fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    async fn fetch_price_for_day(
        &self,
        client: &Client,
        day: chrono::NaiveDate,
        now: chrono::DateTime<chrono::Local>,
    ) -> Result<Option<f64>, PriceError> {
        let url = format!(
            "{}/{}_{}.json",
            self.base_url,
            day.format("%Y/%m-%d"),
            self.config.price_zone
        );
        tracing::info!(url = %url, "Getting electricity price");

        // `url.as_str()` rather than `url`, so the request below does not consume
        // the value this block's error line still wants to report.
        let response = client.get(url.as_str()).send().await?;
        if response.status() != StatusCode::OK {
            tracing::error!(url = %url, status = %response.status(), "Price request failed");
            return Ok(None);
        }

        let json: serde_json::Value = response.json().await?;
        parse_price_data(&json, now).map(Some)
    }

    /// Degraded path for when today's file is unavailable (e.g. not yet published right
    /// after midnight): yesterday's most recent known price beats the configured default.
    /// Only transport errors propagate here - the host already answered for today's file -
    /// every other failure degrades to `fallback_price`.
    async fn fetch_latest_known_price(
        &self,
        client: &Client,
        now: chrono::DateTime<chrono::Local>,
    ) -> Result<f64, PriceError> {
        let yesterday = now.date_naive() - chrono::Duration::days(1);
        let url = format!(
            "{}/{}_{}.json",
            self.base_url,
            yesterday.format("%Y/%m-%d"),
            self.config.price_zone
        );
        tracing::info!(url = %url, "Today's prices unavailable, using yesterday's latest known price");

        let response = client.get(url.as_str()).send().await?;
        if response.status() != StatusCode::OK {
            tracing::error!(
                url = %url,
                status = %response.status(),
                fallback_price = self.fallback_price,
                "Yesterday's prices unavailable, using configured default"
            );
            return Ok(self.fallback_price);
        }

        let json: serde_json::Value = response.json().await?;
        match parse_latest_price(&json, now) {
            Ok(price) => Ok(price),
            Err(err) => {
                tracing::error!(
                    url = %url,
                    error = %err,
                    fallback_price = self.fallback_price,
                    "Yesterday's prices unusable, using configured default"
                );
                Ok(self.fallback_price)
            }
        }
    }
}

impl PriceProvider for ElPrisetJustNuProvider {
    fn get_current_price<'a>(
        &'a self,
        client: &'a Client,
    ) -> Pin<Box<dyn Future<Output = Result<f64, PriceError>> + Send + 'a>> {
        Box::pin(async move {
            // The container TZ is Europe/Berlin, CET/CEST like the Swedish price zones,
            // so deriving the date from `Local::now()` is safe for the supported zones.
            let now = chrono::Local::now();
            let current_price = match self.fetch_price_for_day(client, now.date_naive(), now).await? {
                Some(price) => price,
                None => self.fetch_latest_known_price(client, now).await?,
            };

            tracing::info!(sek_per_kwh = current_price, "Current electricity price");
            Ok(current_price)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ElPrisetJustNuConfig;
    use crate::price_providers::PriceProvider;
    use serde_json::json;

    fn provider() -> super::ElPrisetJustNuProvider {
        super::ElPrisetJustNuProvider::new(
            ElPrisetJustNuConfig {
                price_zone: "SE3".to_string(),
            },
            0.5,
        )
    }

    fn body_with_interval_containing(
        price: f64,
        from: chrono::DateTime<chrono::Local>,
        to: chrono::DateTime<chrono::Local>,
    ) -> String {
        json!([{
            "SEK_per_kWh": price,
            "time_start": from.to_rfc3339(),
            "time_end": to.to_rfc3339(),
        }])
        .to_string()
    }

    fn body_with_fixed_2099_interval(price: f64) -> String {
        json!([{
            "SEK_per_kWh": price,
            "time_start": "2099-01-01T00:00:00+01:00",
            "time_end": "2099-01-01T23:59:59+01:00",
        }])
        .to_string()
    }

    fn body_with_two_past_intervals(
        first_price: f64,
        second_price: f64,
        now: chrono::DateTime<chrono::Local>,
    ) -> String {
        json!([
            {
                "SEK_per_kWh": first_price,
                "time_start": (now - chrono::Duration::hours(2)).to_rfc3339(),
                "time_end": (now - chrono::Duration::hours(1)).to_rfc3339(),
            },
            {
                "SEK_per_kWh": second_price,
                "time_start": (now - chrono::Duration::hours(1)).to_rfc3339(),
                "time_end": now.to_rfc3339(),
            },
        ])
        .to_string()
    }

    fn day_path(day: chrono::NaiveDate) -> String {
        format!("/{}_{}.json", day.format("%Y/%m-%d"), "SE3")
    }

    #[tokio::test]
    async fn test_get_current_price_success() {
        let mut server = mockito::Server::new_async().await;
        let now = chrono::Local::now();
        let mock = server
            .mock("GET", day_path(now.date_naive()).as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                body_with_interval_containing(
                    0.42,
                    now - chrono::Duration::minutes(15),
                    now + chrono::Duration::minutes(15),
                )
                .as_str(),
            )
            .create();

        let provider = provider().with_base_url(server.url().trim_end_matches('/').to_string());
        let price = provider.get_current_price(&reqwest::Client::new()).await.unwrap();

        assert_eq!(price, 0.42);
        mock.assert();
    }

    #[tokio::test]
    async fn test_get_current_price_falls_back_to_yesterday_on_404() {
        let mut server = mockito::Server::new_async().await;
        let now = chrono::Local::now();
        let yesterday = now.date_naive() - chrono::Duration::days(1);
        let mock_today = server
            .mock("GET", day_path(now.date_naive()).as_str())
            .with_status(404)
            .create();
        let mock_yesterday = server
            .mock("GET", day_path(yesterday).as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body_with_two_past_intervals(0.42, 0.77, now).as_str())
            .create();

        let provider = provider().with_base_url(server.url().trim_end_matches('/').to_string());
        let price = provider.get_current_price(&reqwest::Client::new()).await.unwrap();

        assert_eq!(price, 0.77, "yesterday's latest known price must be the one served");
        mock_today.assert();
        mock_yesterday.assert();
    }

    #[tokio::test]
    async fn test_get_current_price_uses_fallback_when_both_days_404() {
        let mut server = mockito::Server::new_async().await;
        let now = chrono::Local::now();
        let yesterday = now.date_naive() - chrono::Duration::days(1);
        let mock_today = server
            .mock("GET", day_path(now.date_naive()).as_str())
            .with_status(404)
            .create();
        let mock_yesterday = server
            .mock("GET", day_path(yesterday).as_str())
            .with_status(404)
            .create();

        let provider = provider().with_base_url(server.url().trim_end_matches('/').to_string());
        let price = provider.get_current_price(&reqwest::Client::new()).await.unwrap();

        assert_eq!(price, 0.5);
        mock_today.assert();
        mock_yesterday.assert();
    }

    #[tokio::test]
    async fn test_get_current_price_yesterday_without_a_started_interval_uses_fallback() {
        let mut server = mockito::Server::new_async().await;
        let yesterday = chrono::Local::now().date_naive() - chrono::Duration::days(1);
        let mock_today = server
            .mock("GET", day_path(chrono::Local::now().date_naive()).as_str())
            .with_status(404)
            .create();
        let mock_yesterday = server
            .mock("GET", day_path(yesterday).as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body_with_fixed_2099_interval(0.77))
            .create();

        let provider = provider().with_base_url(server.url().trim_end_matches('/').to_string());
        let price = provider.get_current_price(&reqwest::Client::new()).await.unwrap();

        // Pins the degraded path: yesterday's file exists but nothing in it has started,
        // so the configured default beats it rather than an error skipping the cycle.
        assert_eq!(price, 0.5);
        mock_today.assert();
        mock_yesterday.assert();
    }

    #[tokio::test]
    async fn test_get_current_price_yesterday_with_unusable_body_uses_fallback() {
        let mut server = mockito::Server::new_async().await;
        let now = chrono::Local::now();
        let yesterday = now.date_naive() - chrono::Duration::days(1);
        let mock_today = server
            .mock("GET", day_path(now.date_naive()).as_str())
            .with_status(404)
            .create();
        let mock_yesterday = server
            .mock("GET", day_path(yesterday).as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!("not-an-array").to_string())
            .create();

        let provider = provider().with_base_url(server.url().trim_end_matches('/').to_string());
        let price = provider.get_current_price(&reqwest::Client::new()).await.unwrap();

        assert_eq!(price, 0.5);
        mock_today.assert();
        mock_yesterday.assert();
    }
}
