use std::collections::HashSet;
use std::env;
use chrono::FixedOffset;

pub struct Config {
    pub bot_token: String,
    pub authorized_ids: HashSet<i64>,
    pub scan_interval_seconds: u64,
    pub scrapingant_api_key: Option<String>,
    pub zenrows_api_key: Option<String>,
}

pub fn parse_id_list(raw: &str) -> Vec<i64> {
    raw.split(',')
        .filter_map(|part| part.trim().parse::<i64>().ok())
        .filter(|&id| id != 0)
        .collect()
}

impl Config {
    pub fn from_env() -> Self {
        dotenvy::dotenv().ok();

        let bot_token = env::var("TELEGRAM_BOT_TOKEN")
            .expect("TELEGRAM_BOT_TOKEN must be set in .env or environment");

        let mut authorized_ids = HashSet::new();
        if let Ok(zidan_raw) = env::var("ZIDAN_ID") {
            authorized_ids.extend(parse_id_list(&zidan_raw));
        }
        if let Ok(partner_raw) = env::var("PARTNER_ID") {
            authorized_ids.extend(parse_id_list(&partner_raw));
        }

        let scan_interval_seconds = env::var("SCAN_INTERVAL")
            .unwrap_or_else(|_| "60".to_string())
            .parse::<u64>()
            .unwrap_or(60);

        let scrapingant_api_key = env::var("SCRAPINGANT_API_KEY").ok()
            .filter(|s| !s.trim().is_empty());

        let zenrows_api_key = env::var("ZENROWS_API_KEY").ok()
            .filter(|s| !s.trim().is_empty());

        Config {
            bot_token,
            authorized_ids,
            scan_interval_seconds,
            scrapingant_api_key,
            zenrows_api_key,
        }
    }

    pub fn is_authorized(&self, user_id: i64) -> bool {
        self.authorized_ids.contains(&user_id)
    }
}

#[allow(dead_code)]
pub fn get_wib_timezone() -> FixedOffset {
    FixedOffset::east_opt(7 * 3600).expect("Valid timezone offset")
}
