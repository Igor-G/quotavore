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
    ("fable-5-1", p(10.0, 50.0, 1.00)),
    ("fable-5", p(10.0, 50.0, 1.00)),
    ("mythos-5-2", p(8.0, 40.0, 0.20)),
    ("mythos-5", p(10.0, 50.0, 1.00)),
    ("opus-5-5", p(4.0, 20.0, 0.20)),
    ("opus-5", p(5.0, 25.0, 0.50)),
    ("opus-4", p(5.0, 25.0, 0.50)),
    ("sonnet-5-5", p(2.0, 10.0, 0.10)),
    ("sonnet-5", p(2.0, 10.0, 0.20)),
    ("sonnet-4", p(3.0, 15.0, 0.30)),
    ("haiku-5-5", p(0.10, 0.50, 0.01)),
    ("haiku-4", p(1.0, 5.0, 0.10)),
];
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
    let p = price_for(model);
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
    fn cost_matches_hand_calculation() {
        // 1M cache-read tokens on opus-5-5 = $0.20
        let c = cost_usd("claude-opus-5-5", 0, 1_000_000, 0, 0, 0, false);
        assert!((c - 0.20).abs() < 1e-9);
        // 1M 1h cache writes on opus-5-5 = 4 * 2 = $8
        let c = cost_usd("claude-opus-5-5", 0, 0, 0, 1_000_000, 0, false);
        assert!((c - 8.0).abs() < 1e-9);
    }
}
