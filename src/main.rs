mod config;
mod database;
mod scraper;
mod bot;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use teloxide::prelude::*;
use log::{info, error};
use tokio::time::{sleep, Duration, Instant};

use crate::config::Config;
use crate::database::{Database, DbMonitoredUrl, DbUser};
use crate::bot::{start_bot, dispatch_jobs_to_user};
use crate::scraper::{scrape_job_listings, parse_rss_jobs, needs_proxy, is_indeed, normalize_url};

const PROXY_SCAN_INTERVAL_SECS: i64 = 600; // 10 minutes for Jobstreet/Glints (ScrapingAnt)
const INDEED_SCAN_INTERVAL_SECS: i64 = 4 * 3600; // 4 hours for Indeed (ZenRows)
const CLEANUP_INTERVAL_SECS: u64 = 24 * 3600; // Once per day

#[derive(Debug, Clone)]
struct ActiveUserContext {
    name: String,
    keywords: Vec<String>,
    banned_keywords: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GroupedMonitoredUrl {
    normalized_url: String,
    url_ids: Vec<i64>,
    user_ids: Vec<i64>,
    latest_scraped_at: Option<i64>,
}

fn required_url_interval_secs(normalized_url: &str) -> i64 {
    if is_indeed(normalized_url) {
        INDEED_SCAN_INTERVAL_SECS
    } else if needs_proxy(normalized_url) {
        PROXY_SCAN_INTERVAL_SECS
    } else {
        0
    }
}

fn is_url_due(last_scraped_at: Option<i64>, now_ts: i64, min_interval_secs: i64) -> bool {
    if min_interval_secs <= 0 {
        return true;
    }
    match last_scraped_at {
        None => true,
        Some(ts) => now_ts.saturating_sub(ts) >= min_interval_secs,
    }
}

fn group_monitored_urls(
    urls: Vec<DbMonitoredUrl>,
    active_user_ids: &HashSet<i64>,
) -> Vec<GroupedMonitoredUrl> {
    let mut groups: Vec<GroupedMonitoredUrl> = Vec::new();
    let mut index_by_url: HashMap<String, usize> = HashMap::new();

    for entry in urls {
        if !active_user_ids.contains(&entry.user_id) {
            continue;
        }
        let norm = normalize_url(&entry.url);
        if let Some(&idx) = index_by_url.get(&norm) {
            let group = &mut groups[idx];
            group.url_ids.push(entry.id);
            if !group.user_ids.contains(&entry.user_id) {
                group.user_ids.push(entry.user_id);
            }
            group.latest_scraped_at = match (group.latest_scraped_at, entry.last_scraped_at) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        } else {
            index_by_url.insert(norm.clone(), groups.len());
            groups.push(GroupedMonitoredUrl {
                normalized_url: norm,
                url_ids: vec![entry.id],
                user_ids: vec![entry.user_id],
                latest_scraped_at: entry.last_scraped_at,
            });
        }
    }

    groups
}

fn group_rss_urls(active_users: &[DbUser]) -> Vec<(String, Vec<i64>)> {
    let mut groups: Vec<(String, Vec<i64>)> = Vec::new();
    let mut index_by_url: HashMap<String, usize> = HashMap::new();

    for user in active_users {
        let Some(raw_rss) = user.rss_url.as_deref() else {
            continue;
        };
        let rss = raw_rss.trim();
        if rss.is_empty() {
            continue;
        }
        if let Some(&idx) = index_by_url.get(rss) {
            if !groups[idx].1.contains(&user.telegram_id) {
                groups[idx].1.push(user.telegram_id);
            }
        } else {
            index_by_url.insert(rss.to_string(), groups.len());
            groups.push((rss.to_string(), vec![user.telegram_id]));
        }
    }

    groups
}

async fn scheduled_scan_loop(bot: Bot, db: Database, config: Arc<Config>) {
    let interval = Duration::from_secs(config.scan_interval_seconds);
    let cleanup_interval = Duration::from_secs(CLEANUP_INTERVAL_SECS);
    let mut last_cleanup = Instant::now();

    info!(
        "Background scheduler loop started. Direct scan every {}s, proxy scan every {}s, Indeed scan every {}s...",
        config.scan_interval_seconds, PROXY_SCAN_INTERVAL_SECS, INDEED_SCAN_INTERVAL_SECS
    );

    loop {
        // Run database cleanup once per day (startup already cleans once)
        if last_cleanup.elapsed() >= cleanup_interval {
            if let Err(e) = db.clean_old_jobs(90).await {
                error!("Database cleanup error: {}", e);
            }
            last_cleanup = Instant::now();
        }

        match db.get_all_users().await {
            Ok(all_users) => {
                if all_users.is_empty() {
                    info!("No registered users, skipping scan cycle.");
                } else {
                    let active_users: Vec<DbUser> = all_users
                        .into_iter()
                        .filter(|u| u.active != 0)
                        .collect();

                    if active_users.is_empty() {
                        info!("No active users, skipping scan cycle.");
                    } else {
                        let active_user_ids: HashSet<i64> = active_users
                            .iter()
                            .map(|u| u.telegram_id)
                            .collect();

                        let user_contexts: HashMap<i64, ActiveUserContext> = active_users
                            .iter()
                            .map(|u| {
                                (
                                    u.telegram_id,
                                    ActiveUserContext {
                                        name: u.name.clone().unwrap_or_else(|| "Unknown".to_string()),
                                        keywords: u.parsed_keywords(),
                                        banned_keywords: u.parsed_banned_keywords(),
                                    },
                                )
                            })
                            .collect();

                        // 1. Deduplicated RSS Scan across active users
                        let rss_groups = group_rss_urls(&active_users);
                        let rss_group_count = rss_groups.len();
                        for (idx, (rss_url, subscriber_ids)) in rss_groups.into_iter().enumerate() {
                            match parse_rss_jobs(&rss_url).await {
                                Ok(jobs) => {
                                    for uid in subscriber_ids {
                                        if let Some(ctx) = user_contexts.get(&uid) {
                                            let stats = dispatch_jobs_to_user(
                                                &bot,
                                                &db,
                                                uid,
                                                &jobs,
                                                &ctx.keywords,
                                                &ctx.banned_keywords,
                                                Some("rss"),
                                            )
                                            .await;
                                            info!("RSS scan done for {}: {} notified", ctx.name, stats.sent);
                                        }
                                    }
                                }
                                Err(e) => {
                                    error!("RSS scan failed for {}: {}", rss_url, e);
                                }
                            }

                            if idx + 1 < rss_group_count {
                                sleep(Duration::from_secs(2)).await;
                            }
                        }

                        // 2. Deduplicated Monitored URLs Scan with SQLite-persisted timers
                        let proxy_key = config.scrapingant_api_key.as_deref();
                        let zenrows_key = config.zenrows_api_key.as_deref();
                        match db.get_all_monitored_urls().await {
                            Ok(all_urls) => {
                                let grouped_urls = group_monitored_urls(all_urls, &active_user_ids);
                                let now_ts = chrono::Utc::now().timestamp();
                                let mut scraped_any = false;

                                for group in grouped_urls {
                                    let min_interval = required_url_interval_secs(&group.normalized_url);
                                    if !is_url_due(group.latest_scraped_at, now_ts, min_interval) {
                                        continue;
                                    }

                                    if scraped_any {
                                        // Sleep between actual network scrapes to prevent aggressive scraping
                                        sleep(Duration::from_secs(2)).await;
                                    }
                                    scraped_any = true;

                                    let jobs = scrape_job_listings(&group.normalized_url, proxy_key, zenrows_key).await;
                                    let scraped_ts = chrono::Utc::now().timestamp();
                                    if let Err(e) = db.mark_urls_scraped(&group.url_ids, scraped_ts).await {
                                        error!("Failed to persist last_scraped_at for {}: {}", group.normalized_url, e);
                                    }

                                    let mut total_sent_for_url = 0;
                                    for uid in &group.user_ids {
                                        if let Some(ctx) = user_contexts.get(uid) {
                                            let stats = dispatch_jobs_to_user(
                                                &bot,
                                                &db,
                                                *uid,
                                                &jobs,
                                                &ctx.keywords,
                                                &ctx.banned_keywords,
                                                None,
                                            )
                                            .await;
                                            total_sent_for_url += stats.sent;
                                        }
                                    }

                                    info!(
                                        "Monitored URL done ({} subscriber(s)): {} -> {} notified",
                                        group.user_ids.len(),
                                        group.normalized_url,
                                        total_sent_for_url
                                    );
                                }
                            }
                            Err(e) => {
                                error!("Failed to fetch monitored URLs: {}", e);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                error!("Failed to fetch users: {}", e);
            }
        }

        info!("Next scheduled scan cycle in {} seconds...", config.scan_interval_seconds);
        sleep(interval).await;
    }
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    // Initialize logging safely, honoring RUST_LOG if set
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    info!("==================================================");
    info!("Career Scout Agent (Rust Edition) Starting...");
    info!("==================================================");

    let config = Arc::new(Config::from_env());
    let db = match Database::init().await {
        Ok(database) => database,
        Err(e) => {
            error!("Fatal database initialization error: {}", e);
            return;
        }
    };

    // Run database cleanup on startup (keep 90 days of history)
    let _ = db.clean_old_jobs(90).await;

    let bot = Bot::new(&config.bot_token);

    // Spawn the scheduler loop
    let scheduler_bot = bot.clone();
    let scheduler_db = db.clone();
    let scheduler_config = config.clone();
    tokio::spawn(async move {
        scheduled_scan_loop(scheduler_bot, scheduler_db, scheduler_config).await;
    });

    // Start bot dispatch
    start_bot(bot, db, config).await;
}
