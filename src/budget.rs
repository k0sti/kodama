use std::fmt;
use std::sync::{Arc, Mutex};

/// Hard spend cap enforced in code across all model calls (main loop and `ask`).
pub const HARD_SPEND_CAP_USD: f64 = 1.00;

/// Token pricing in USD per 1,000,000 tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_per_million: f64,
    pub cached_input_per_million: f64,
    pub output_per_million: f64,
}

impl ModelPricing {
    /// Pricing for Together AI's `deepseek-ai/DeepSeek-V4.1-Flash` model.
    pub const DEEPSEEK_V4_1_FLASH: Self = Self {
        input_per_million: 0.30,
        cached_input_per_million: 0.006,
        output_per_million: 1.20,
    };

    /// Returns known Together AI pricing for a model id, defaulting to DeepSeek V4.1 Flash.
    pub fn for_model(model: &str) -> Self {
        match model {
            "deepseek-ai/DeepSeek-V4.1-Flash-1214" => Self {
                input_per_million: 0.24,
                cached_input_per_million: 0.0048,
                output_per_million: 0.96,
            },
            "deepseek-ai/DeepSeek-V4.1-Flash-1214-fast" => Self {
                input_per_million: 0.48,
                cached_input_per_million: 0.0096,
                output_per_million: 1.92,
            },
            "deepseek-ai/DeepSeek-V4.1-Flash-1017-fast" => Self {
                input_per_million: 0.60,
                cached_input_per_million: 0.012,
                output_per_million: 2.40,
            },
            _ => Self::DEEPSEEK_V4_1_FLASH,
        }
    }
}

/// Token usage reported for a single model call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
}

impl Usage {
    pub fn total_tokens(self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    pub fn cost_usd(self, pricing: ModelPricing) -> f64 {
        let uncached_input = self.prompt_tokens.saturating_sub(self.cached_tokens);
        let input_cost = (uncached_input as f64) * pricing.input_per_million / 1_000_000.0;
        let cached_cost =
            (self.cached_tokens as f64) * pricing.cached_input_per_million / 1_000_000.0;
        let output_cost =
            (self.completion_tokens as f64) * pricing.output_per_million / 1_000_000.0;
        input_cost + cached_cost + output_cost
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetSnapshot {
    pub spent_usd: f64,
    pub cap_usd: f64,
    pub remaining_usd: f64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub last_context_tokens: u64,
    pub calls: u64,
}

impl BudgetSnapshot {
    pub fn ok(self) -> bool {
        self.spent_usd < self.cap_usd
    }
}

impl fmt::Display for BudgetSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "spent ${:.6}/${:.2} calls={} tokens in={} cached={} out={}",
            self.spent_usd,
            self.cap_usd,
            self.calls,
            self.input_tokens,
            self.cached_tokens,
            self.output_tokens,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CallRecord {
    pub call_cost_usd: f64,
    pub usage: Usage,
    pub snapshot: BudgetSnapshot,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetExceeded {
    pub spent_usd: f64,
    pub cap_usd: f64,
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "hard spend cap reached: spent ${:.6} of ${:.2} limit",
            self.spent_usd, self.cap_usd
        )
    }
}

impl std::error::Error for BudgetExceeded {}

#[derive(Debug)]
struct BudgetState {
    cap_usd: f64,
    spent_usd: f64,
    input_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
    last_context_tokens: u64,
    calls: u64,
}

/// Thread-safe shared spend tracker enforcing `HARD_SPEND_CAP_USD`.
#[derive(Debug, Clone)]
pub struct Budget {
    state: Arc<Mutex<BudgetState>>,
    log_to_stderr: bool,
}

impl Budget {
    pub fn new(requested_cap_usd: f64) -> Self {
        Self::with_logging(requested_cap_usd, true)
    }

    pub fn with_logging(requested_cap_usd: f64, log_to_stderr: bool) -> Self {
        let cap_usd = if requested_cap_usd.is_nan() {
            HARD_SPEND_CAP_USD
        } else {
            requested_cap_usd.clamp(0.0, HARD_SPEND_CAP_USD)
        };
        Self {
            state: Arc::new(Mutex::new(BudgetState {
                cap_usd,
                spent_usd: 0.0,
                input_tokens: 0,
                cached_tokens: 0,
                output_tokens: 0,
                last_context_tokens: 0,
                calls: 0,
            })),
            log_to_stderr,
        }
    }

    pub fn check_available(&self) -> Result<BudgetSnapshot, BudgetExceeded> {
        let snap = self.snapshot();
        if snap.spent_usd >= snap.cap_usd {
            Err(BudgetExceeded {
                spent_usd: snap.spent_usd,
                cap_usd: snap.cap_usd,
            })
        } else {
            Ok(snap)
        }
    }

    pub fn record(&self, model: &str, usage: Usage) -> CallRecord {
        let pricing = ModelPricing::for_model(model);
        let call_cost_usd = usage.cost_usd(pricing);
        let mut state = self.state.lock().expect("budget mutex poisoned");
        state.calls = state.calls.saturating_add(1);
        state.input_tokens = state.input_tokens.saturating_add(usage.prompt_tokens);
        state.cached_tokens = state.cached_tokens.saturating_add(usage.cached_tokens);
        state.output_tokens = state.output_tokens.saturating_add(usage.completion_tokens);
        state.last_context_tokens = usage.total_tokens();
        state.spent_usd += call_cost_usd;

        let snapshot = BudgetSnapshot {
            spent_usd: state.spent_usd,
            cap_usd: state.cap_usd,
            remaining_usd: (state.cap_usd - state.spent_usd).max(0.0),
            input_tokens: state.input_tokens,
            cached_tokens: state.cached_tokens,
            output_tokens: state.output_tokens,
            last_context_tokens: state.last_context_tokens,
            calls: state.calls,
        };
        drop(state);

        if self.log_to_stderr {
            eprintln!(
                "[kodama] call #{} model={} in={} (cached={}) out={} cost=${:.6} total=${:.6}/${:.2}",
                snapshot.calls,
                model,
                usage.prompt_tokens,
                usage.cached_tokens,
                usage.completion_tokens,
                call_cost_usd,
                snapshot.spent_usd,
                snapshot.cap_usd,
            );
        }

        CallRecord {
            call_cost_usd,
            usage,
            snapshot,
        }
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        let state = self.state.lock().expect("budget mutex poisoned");
        BudgetSnapshot {
            spent_usd: state.spent_usd,
            cap_usd: state.cap_usd,
            remaining_usd: (state.cap_usd - state.spent_usd).max(0.0),
            input_tokens: state.input_tokens,
            cached_tokens: state.cached_tokens,
            output_tokens: state.output_tokens,
            last_context_tokens: state.last_context_tokens,
            calls: state.calls,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_cap_cannot_be_exceeded_by_config() {
        let budget = Budget::with_logging(50.0, false);
        assert_eq!(budget.snapshot().cap_usd, HARD_SPEND_CAP_USD);
    }

    #[test]
    fn usage_cost_and_cap_enforcement() {
        let budget = Budget::with_logging(0.001, false);
        assert!(budget.check_available().is_ok());

        let rec = budget.record(
            "deepseek-ai/DeepSeek-V4.1-Flash",
            Usage {
                prompt_tokens: 1_000,
                cached_tokens: 500,
                completion_tokens: 1_000,
            },
        );
        // 500 * 0.30/1M + 500 * 0.006/1M + 1000 * 1.20/1M = 0.00015 + 0.000003 + 0.0012 = 0.001353
        assert!((rec.call_cost_usd - 0.001353).abs() < 1e-9);
        assert!(!rec.snapshot.ok());
        assert!(budget.check_available().is_err());
    }

    #[test]
    fn snapshot_display_is_concise() {
        let snapshot = BudgetSnapshot {
            spent_usd: 0.001353,
            cap_usd: 1.0,
            remaining_usd: 0.998647,
            input_tokens: 1_000,
            cached_tokens: 500,
            output_tokens: 1_000,
            last_context_tokens: 2_000,
            calls: 3,
        };
        assert_eq!(
            snapshot.to_string(),
            "spent $0.001353/$1.00 calls=3 tokens in=1000 cached=500 out=1000"
        );
    }
}
