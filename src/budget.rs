use std::fmt;
use std::sync::{Arc, Mutex};

/// Hard spend cap enforced in code across all model calls (main loop and `ask`).
pub const HARD_SPEND_CAP_USD: f64 = 1.00;

/// The most one chat-only turn can cost, and the sizes that keep it below that.
pub const CHAT_TURN_MICRO_USD: u64 = 15_000;
pub const CHAT_INPUT_LIMIT: usize = 32_768;
pub const CHAT_OUTPUT_LIMIT: u32 = 4096;

pub const LOCAL_PREFIX: &str = "local/";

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

    /// Models on the person's own machine, named `local/MODEL`, and those that OpenRouter gives for nothing.
    pub const FREE: Self = Self {
        input_per_million: 0.0,
        cached_input_per_million: 0.0,
        output_per_million: 0.0,
    };

    /// Whether the price of a model is known, rather than assumed.
    pub fn known(model: &str) -> bool {
        model == crate::together::DEFAULT_MODEL
            || Self::for_model(model) != Self::DEEPSEEK_V4_1_FLASH
    }

    /// Returns known Together AI pricing for a model id, defaulting to DeepSeek V4.1 Flash.
    pub fn for_model(model: &str) -> Self {
        match model {
            local if local.starts_with(LOCAL_PREFIX) => Self::FREE,
            free if free.ends_with(":free") || free == "openrouter/free" => Self::FREE,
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
    chat_reserved_micro_usd: u64,
    /// Set aside for requests that are still running.
    held_usd: f64,
}

/// Thread-safe shared spend tracker enforcing `HARD_SPEND_CAP_USD`.
/// A child's spending also counts against every budget above it.
#[derive(Debug, Clone)]
pub struct Budget {
    state: Arc<Mutex<BudgetState>>,
    parent: Option<Arc<Budget>>,
    log_to_stderr: bool,
}

/// Money set aside for one request. Dropping it releases what was not recorded.
#[derive(Debug)]
pub struct Hold {
    budget: Budget,
    amount: f64,
}

impl Drop for Hold {
    fn drop(&mut self) {
        for budget in self.budget.chain() {
            let mut state = budget.state.lock().expect("budget mutex poisoned");
            state.held_usd = (state.held_usd - self.amount).max(0.0);
        }
    }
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
                held_usd: 0.0,
                chat_reserved_micro_usd: 0,
            })),
            parent: None,
            log_to_stderr,
        }
    }

    /// A budget that draws from this one. The cap is a limit, not a share set
    /// aside: what a child leaves unspent stays available to the others.
    pub fn child(&self, cap_usd: f64) -> Self {
        let mut child = Self::with_logging(cap_usd, self.log_to_stderr);
        child.parent = Some(Arc::new(self.clone()));
        child
    }

    fn chain(&self) -> impl Iterator<Item = &Budget> {
        std::iter::successors(Some(self), |budget| budget.parent.as_deref())
    }

    /// What can still be promised to a new request, here and in every parent.
    pub fn available(&self) -> f64 {
        self.chain()
            .map(|budget| {
                let state = budget.state.lock().expect("budget mutex poisoned");
                state.cap_usd - state.spent_usd - state.held_usd
            })
            .fold(f64::INFINITY, f64::min)
            .max(0.0)
    }

    /// Set aside the most a request can cost, so that simultaneous requests
    /// can't together exceed a cap.
    pub fn hold(&self, amount: f64) -> Result<Hold, BudgetExceeded> {
        // Children lock before their parents everywhere, so this can't deadlock.
        let mut states: Vec<_> = self
            .chain()
            .map(|budget| budget.state.lock().expect("budget mutex poisoned"))
            .collect();
        if let Some(full) = states
            .iter()
            .find(|s| s.spent_usd + s.held_usd + amount > s.cap_usd + 1e-9)
        {
            return Err(BudgetExceeded {
                spent_usd: full.spent_usd,
                cap_usd: full.cap_usd,
            });
        }
        for state in &mut states {
            state.held_usd += amount;
        }
        drop(states);
        Ok(Hold {
            budget: self.clone(),
            amount,
        })
    }

    /// Reserve a whole chat turn for the life of the process, even if it fails.
    /// Reported spending overlaps this and is only for display.
    pub(crate) fn reserve_chat_turn(&self, micros: u64) -> bool {
        let mut state = self.state.lock().expect("budget mutex poisoned");
        let next = state.chat_reserved_micro_usd + micros;
        if next as f64 / 1e6 > state.cap_usd
            || state.spent_usd + micros as f64 / 1e6 > state.cap_usd
        {
            return false;
        }
        state.chat_reserved_micro_usd = next;
        true
    }

    pub fn check_available(&self) -> Result<BudgetSnapshot, BudgetExceeded> {
        for budget in self.chain() {
            let snap = budget.snapshot();
            if !snap.ok() {
                return Err(BudgetExceeded {
                    spent_usd: snap.spent_usd,
                    cap_usd: snap.cap_usd,
                });
            }
        }
        Ok(self.snapshot())
    }

    pub fn record(&self, model: &str, usage: Usage) -> CallRecord {
        let pricing = ModelPricing::for_model(model);
        let call_cost_usd = usage.cost_usd(pricing);
        for budget in self.chain() {
            let mut state = budget.state.lock().expect("budget mutex poisoned");
            state.calls = state.calls.saturating_add(1);
            state.input_tokens = state.input_tokens.saturating_add(usage.prompt_tokens);
            state.cached_tokens = state.cached_tokens.saturating_add(usage.cached_tokens);
            state.output_tokens = state.output_tokens.saturating_add(usage.completion_tokens);
            state.last_context_tokens = usage.total_tokens();
            state.spent_usd += call_cost_usd;
        }
        let snapshot = self.snapshot();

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
    fn children_share_one_pool_and_keep_their_own_cap() {
        let parent = Budget::with_logging(0.010, false);
        let (a, b) = (parent.child(0.008), parent.child(0.008));
        let first = a.hold(0.006).unwrap();
        // The parent has only 0.004 left to promise, whatever b's cap says.
        assert!(b.hold(0.006).is_err());
        assert!(a.hold(0.003).is_err());
        assert!((b.available() - 0.004).abs() < 1e-9);
        drop(first);
        assert!(b.hold(0.006).is_ok());
        let usage = Usage {
            completion_tokens: 5_000,
            ..Usage::default()
        };
        a.record("deepseek-ai/DeepSeek-V4.1-Flash", usage);
        assert!((parent.snapshot().spent_usd - 0.006).abs() < 1e-9);
        assert_eq!(b.snapshot().calls, 0);
        assert!((b.available() - 0.004).abs() < 1e-9);
    }

    #[test]
    fn simultaneous_holds_never_pass_the_cap() {
        let parent = Budget::with_logging(0.010, false);
        let held: Vec<_> = std::thread::scope(|scope| {
            let tries: Vec<_> = (0..16)
                .map(|_| {
                    let child = parent.child(0.010);
                    scope.spawn(move || child.hold(0.003).ok())
                })
                .collect();
            tries
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect()
        });
        assert_eq!(held.len(), 3);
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
