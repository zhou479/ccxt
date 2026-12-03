use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::binance::{Binance, Endpoint, UpstreamError};
use crate::now_ms;

pub const SPOT: &str = "https://data-api.binance.vision/api/v3";
const LISTING_AGE: i64 = 15_000;

/// 币安 U 本位合约，或现货（只用来核对币种身份）。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Kind {
    Futures,
    Spot,
}

#[derive(Clone)]
pub struct Instrument {
    pub id: String,
    pub base: String,
    pub quote: String,
    pub coin: String,
    pub contract_type: String,
}

impl Instrument {
    fn new(id: &str, base: &str, coin: &str, contract_type: &str) -> Self {
        Self {
            id: id.into(),
            base: base.into(),
            quote: "USDT".into(),
            coin: coin.into(),
            contract_type: contract_type.into(),
        }
    }
}

#[derive(Clone, Default)]
struct Listing {
    instruments: Vec<Instrument>,
}

#[derive(Clone, Copy, Debug)]
pub enum MarketError {
    Missing,
    RateLimit,
    Unavailable,
}

impl From<UpstreamError> for MarketError {
    fn from(error: UpstreamError) -> Self {
        match error {
            UpstreamError::RateLimit => Self::RateLimit,
            UpstreamError::Missing => Self::Missing,
            UpstreamError::Unavailable => Self::Unavailable,
        }
    }
}

pub struct Snapshot<T> {
    pub value: T,
    pub until: i64,
}
type Entry<T> = Arc<Mutex<Option<Snapshot<T>>>>;

pub struct Cache<K, T>(Mutex<HashMap<K, Entry<T>>>);

impl<K: Eq + Hash, T> Cache<K, T> {
    pub fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    pub async fn entry(&self, key: K) -> Entry<T> {
        Arc::clone(self.0.lock().await.entry(key).or_default())
    }
}

pub struct Markets {
    pub binance: Arc<Binance>,
    client: Client,
    listings: Cache<Kind, Listing>,
    coins: Cache<String, String>,
}

impl Markets {
    pub fn new(binance: Arc<Binance>) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .user_agent(crate::HTTP_USER_AGENT)
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            binance,
            client,
            listings: Cache::new(),
            coins: Cache::new(),
        })
    }

    pub async fn http(
        &self,
        base: &str,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, MarketError> {
        let response = self
            .client
            .get(format!("{base}/{path}"))
            .query(query)
            .send()
            .await
            .map_err(|_| MarketError::Unavailable)?;
        if matches!(response.status().as_u16(), 418 | 429) {
            return Err(MarketError::RateLimit);
        }
        if !response.status().is_success() {
            return Err(MarketError::Unavailable);
        }
        response.json().await.map_err(|_| MarketError::Unavailable)
    }

    async fn listing(&self, kind: Kind, age: i64) -> Result<Listing, MarketError> {
        let entry = self.listings.entry(kind).await;
        let mut cache = entry.lock().await;
        if let Some(snapshot) = cache
            .as_ref()
            .filter(|snapshot| snapshot.until + age > now_ms())
        {
            return Ok(snapshot.value.clone());
        }
        match self.load(kind).await {
            Ok(instruments) => {
                let listing = Listing { instruments };
                *cache = Some(Snapshot {
                    until: now_ms(),
                    value: listing.clone(),
                });
                Ok(listing)
            }
            // 拉取失败时先用上次的列表顶着。
            Err(error) => cache.as_ref().map(|entry| entry.value.clone()).ok_or(error),
        }
    }

    pub async fn instrument(&self, kind: Kind, symbol: &str) -> Result<Instrument, MarketError> {
        self.listing(kind, LISTING_AGE)
            .await?
            .instruments
            .into_iter()
            .find(|pair| pair.id == symbol)
            .ok_or(MarketError::Missing)
    }

    async fn load(&self, kind: Kind) -> Result<Vec<Instrument>, MarketError> {
        match kind {
            Kind::Futures => {
                let directory = self.binance.directory(3_000).await?;
                let mut pairs = Vec::with_capacity(directory.contracts.len());
                for contract in directory.contracts {
                    let base = contract.base.to_uppercase();
                    let coin = self.binance_coin(&contract.id, &base).await;
                    pairs.push(Instrument::new(&contract.id, &contract.base, &coin, &contract.kind));
                }
                Ok(pairs)
            }
            Kind::Spot => {
                let rows = self
                    .http(
                        SPOT,
                        "exchangeInfo",
                        &[("symbolStatus", "TRADING"), ("showPermissionSets", "false")],
                    )
                    .await?;
                let rows = rows["symbols"].as_array().ok_or(MarketError::Unavailable)?;
                Ok(rows
                    .iter()
                    .filter(|row| row["isSpotTradingAllowed"] == true)
                    .filter_map(|row| {
                        listed_pair(row).map(|(id, base)| {
                            Instrument::new(id, base, &base.to_uppercase(), "SPOT")
                        })
                    })
                    .collect())
            }
        }
    }

    async fn binance_coin(&self, symbol: &str, base: &str) -> String {
        if let Some(coin) = bundled_coin(base) {
            return coin.to_owned();
        }
        let Some(underlying) = bundle_candidate(base) else {
            return base.to_owned();
        };
        let entry = self.coins.entry(symbol.to_owned()).await;
        let mut cache = entry.lock().await;
        if let Some(snapshot) = cache.as_ref().filter(|snapshot| snapshot.until > now_ms()) {
            return snapshot.value.clone();
        }
        let response: Result<Value, _> = self
            .binance
            .get(Endpoint::Constituents, json!({"symbol": symbol}))
            .await;
        let expected = format!("{underlying}USDT");
        let coin = if response.as_ref().is_ok_and(|index| {
            index["symbol"] == symbol
                && index["constituents"].as_array().is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["exchange"]
                            .as_str()
                            .is_some_and(|value| value.eq_ignore_ascii_case("binance"))
                            && row["symbol"]
                                .as_str()
                                .is_some_and(|value| value.eq_ignore_ascii_case(&expected))
                    })
                })
        }) {
            underlying
        } else {
            base
        }
        .to_owned();
        let duration = if response.is_ok() {
            1_800_000
        } else {
            LISTING_AGE
        };
        *cache = Some(Snapshot {
            value: coin.clone(),
            until: now_ms() + duration,
        });
        coin
    }

}

fn listed_pair(row: &Value) -> Option<(&str, &str)> {
    if row["status"] != "TRADING" || row["quoteAsset"] != "USDT" {
        return None;
    }
    Some((row["symbol"].as_str()?, row["baseAsset"].as_str()?))
}

pub fn bundled_coin(base: &str) -> Option<&str> {
    Some(match base {
        "1000SHIB" => "SHIB",
        "1000XEC" => "XEC",
        "1000LUNC" => "LUNC",
        "1000PEPE" => "PEPE",
        "1000FLOKI" => "FLOKI",
        "1000BONK" => "BONK",
        "1000000MOG" => "MOG",
        "1000CAT" | "1000CHEEMS" | "1000SATS" | "1000RATS" | "1MBABYDOGE" => base,
        _ => return None,
    })
}

pub fn bundle_candidate(base: &str) -> Option<&str> {
    let digits = base.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || base.starts_with('0') {
        return None;
    }
    let (prefix, suffix) = base.split_at(digits);
    let zeros = prefix.starts_with('1')
        && prefix.len() >= 4
        && prefix[1..].bytes().all(|byte| byte == b'0');
    let suffix = if zeros
        && suffix
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_uppercase)
    {
        suffix
    } else {
        suffix.strip_prefix(['K', 'M'])?
    };
    (suffix
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_uppercase)
        && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    .then_some(suffix)
}
