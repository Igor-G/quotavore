//! List prices per million tokens, used as a PROXY for plan-limit consumption.
//! Anthropic does not publish how subscription limits are weighted; the real
//! percentage comes from the status line meter, and the hub calibrates $ -> %.

#[derive(Clone, Copy, Debug)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
}

const fn p(input: f64, output: f64, cache_read: f64) -> Price {
    Price { input, output, cache_read }
}

/// Longest matching prefix wins, so "opus-5-5" beats "opus-5".
const TABLE: &[(&str, Price)] = &[
    ("fable-5-2", p(8.0, 40.0, 0.20)),
    ("fable-5-1", p(10.0, 50.0, 0.25)),
    ("fable-5", p(10.0, 50.0, 1.00)),
    ("mythos-5-2", p(8.0, 40.0, 0.20)),
    ("mythos-5-1", p(10.0, 50.0, 0.25)),
    ("mythos-5", p(10.0, 50.0, 1.00)),
    ("opus-5-6", p(4.0, 20.0, 0.20)),
    ("opus-5-5", p(4.0, 20.0, 0.20)),
    ("opus-5", p(5.0, 25.0, 0.50)),
    ("opus-4", p(5.0, 25.0, 0.50)),
    ("opus-4-1", p(15.0, 75.0, 1.50)),
    ("opus-4-0", p(15.0, 75.0, 1.50)),
    ("opus-4-20", p(15.0, 75.0, 1.50)), // claude-opus-4-20250514
    ("sonnet-5-6", p(2.0, 10.0, 0.10)),
    ("sonnet-5-5", p(2.0, 10.0, 0.10)),
    ("sonnet-5", p(2.0, 10.0, 0.20)),
    ("sonnet-4", p(3.0, 15.0, 0.30)),
    ("haiku-5-5", p(0.10, 0.50, 0.01)),
    ("haiku-4", p(1.0, 5.0, 0.10)),
];
/// Models that cost more per token once a request's prompt (input, cache reads and cache writes)
/// is over a size: (model, tokens, the price then). `TABLE` has the price up to there.
const LONG: &[(&str, u64, Price)] = &[("haiku-5-5", 100_000, p(0.50, 2.50, 0.05))];
const FALLBACK: Price = p(5.0, 25.0, 0.50);

pub const CACHE_WRITE_5M: f64 = 1.25;
pub const CACHE_WRITE_1H: f64 = 2.0;
pub const FAST_MODE: f64 = 2.0;

fn normalize(model: &str) -> &str {
    let m = model.strip_prefix("claude-").unwrap_or(model);
    m.split('[').next().unwrap_or(m) // drop "[1m]" style suffixes
}

pub fn price_for(model: &str) -> Price {
    let m = normalize(model);
    TABLE
        .iter()
        .filter(|(k, _)| m.starts_with(k))
        .max_by_key(|(k, _)| k.len())
        .map(|(_, p)| *p)
        .unwrap_or(FALLBACK)
}

fn long_for(model: &str) -> Option<&'static (&'static str, u64, Price)> {
    let m = normalize(model);
    LONG.iter().find(|(k, ..)| m.starts_with(k))
}

/// Does this model's price depend on each request's size? Then a day's requests summed into one
/// row can't be priced from their totals.
pub fn by_size(model: &str) -> bool {
    long_for(model).is_some()
}

pub fn family(model: &str) -> &'static str {
    let m = model.to_ascii_lowercase();
    for f in ["opus", "sonnet", "haiku", "fable", "mythos"] {
        if m.contains(f) {
            return f;
        }
    }
    "other"
}

#[allow(clippy::too_many_arguments)]
pub fn cost_usd(model: &str, input: u64, cache_read: u64, cw5m: u64, cw1h: u64, output: u64, fast: bool) -> f64 {
    let prompt = input.saturating_add(cache_read).saturating_add(cw5m).saturating_add(cw1h);
    let p = long_for(model).filter(|(_, over, _)| prompt > *over).map_or_else(|| price_for(model), |(.., p)| *p);
    let c = input as f64 * p.input
        + cache_read as f64 * p.cache_read
        + cw5m as f64 * p.input * CACHE_WRITE_5M
        + cw1h as f64 * p.input * CACHE_WRITE_1H
        + output as f64 * p.output;
    c / 1_000_000.0 * if fast { FAST_MODE } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_wins() {
        assert_eq!(price_for("claude-opus-5-5").input, 4.0);
        assert_eq!(price_for("claude-opus-5").input, 5.0);
        assert_eq!(price_for("claude-opus-5-5[1m]").input, 4.0);
        assert_eq!(price_for("claude-sonnet-5-5").cache_read, 0.10);
    }

    #[test]
    fn list_prices_by_version() {
        let all = |m: &str| { let p = price_for(m); (p.input, p.output, p.cache_read) };
        assert_eq!(all("claude-opus-5-6"), (4.0, 20.0, 0.20));
        assert_eq!(all("claude-sonnet-5-6"), (2.0, 10.0, 0.10));
        assert_eq!(all("claude-sonnet-5"), (2.0, 10.0, 0.20));
        assert_eq!(all("claude-fable-5-1"), (10.0, 50.0, 0.25));
        assert_eq!(all("claude-mythos-5-1"), (10.0, 50.0, 0.25));
        assert_eq!(all("claude-opus-4-1-20250805"), (15.0, 75.0, 1.50));
        assert_eq!(all("claude-opus-4-20250514"), (15.0, 75.0, 1.50));
        assert_eq!(all("claude-opus-4-8"), (5.0, 25.0, 0.50));
    }

    #[test]
    fn haiku_costs_more_over_100k_tokens_of_prompt() {
        let c = |read, write| cost_usd("claude-haiku-5-5", 0, read, write, 0, 0, false);
        assert!((c(100_000, 0) - 0.001).abs() < 1e-12);
        assert!((c(200_000, 0) - 0.01).abs() < 1e-12);
        // what is written to the cache is part of the prompt
        assert!((c(90_000, 20_000) - (0.0045 + 0.0125)).abs() < 1e-12);
        assert!(by_size("claude-haiku-5-5-20260901") && !by_size("claude-haiku-4-5"));
    }

    #[test]
    fn cost_matches_hand_calculation() {
        // 1M cache-read tokens on opus-5-5 = $0.20
        let c = cost_usd("claude-opus-5-5", 0, 1_000_000, 0, 0, 0, false);
        assert!((c - 0.20).abs() < 1e-9);
        // 1M 1h cache writes on opus-5-5 = 4 * 2 = $8
        let c = cost_usd("claude-opus-5-5", 0, 0, 0, 1_000_000, 0, false);
        assert!((c - 8.0).abs() < 1e-9);
    }
}
