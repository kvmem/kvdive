use regex::Regex;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

static CANCEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:停|停下|停止|别动|别做了|算了|取消|不用了|不要了|先停一下|stop|cancel|never\s*mind|abort)[。，！!.\s]*$").unwrap()
});
static BACKCHANNEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:嗯|哦|好|好的|行|可以|对|ok|okay|yes|yeah|uh\s*huh)[。，！!.\s]*$")
        .unwrap()
});
static STEER_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:不对|不是|换一个|改为|改成|别|不要|先不|等等|actually|wait|no[,\s]|instead)",
    )
    .unwrap()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnMode {
    New,
    Cancel,
    Steer,
    Followup,
    Backchannel,
}

#[derive(Debug, Clone)]
pub struct ClassifiedTurn {
    pub mode: TurnMode,
    pub text: String,
    pub prompt: String,
}

#[derive(Debug, Clone)]
pub struct TurnTracker {
    followup_window: Duration,
    last_spoken: Option<String>,
    last_reply: Option<String>,
    last_at: Option<Instant>,
    interrupted_spoken: Option<String>,
    interrupted_receipts: usize,
    active_receipts: usize,
}

impl TurnTracker {
    pub fn new(followup_ms: u64) -> Self {
        Self {
            followup_window: Duration::from_millis(followup_ms),
            last_spoken: None,
            last_reply: None,
            last_at: None,
            interrupted_spoken: None,
            interrupted_receipts: 0,
            active_receipts: 0,
        }
    }

    pub fn begin(&mut self, spoken: &str) {
        self.last_spoken = Some(spoken.to_string());
        self.active_receipts = 0;
    }

    pub fn receipt(&mut self) {
        self.active_receipts += 1;
    }

    pub fn interrupt(&mut self) {
        if let Some(prev) = self.last_spoken.clone() {
            self.interrupted_spoken = Some(prev);
            self.interrupted_receipts = self.active_receipts;
        }
        self.last_at = Some(Instant::now());
    }

    pub fn complete(&mut self, reply: &str) {
        self.last_reply = Some(reply.to_string());
        self.last_at = Some(Instant::now());
        self.interrupted_spoken = None;
        self.interrupted_receipts = 0;
    }

    pub fn clear(&mut self) {
        self.last_spoken = None;
        self.last_reply = None;
        self.last_at = None;
        self.interrupted_spoken = None;
        self.interrupted_receipts = 0;
        self.active_receipts = 0;
    }

    pub fn classify(&self, raw: &str) -> ClassifiedTurn {
        let text = raw.trim().to_string();
        if CANCEL_RE.is_match(&text) {
            return ClassifiedTurn {
                mode: TurnMode::Cancel,
                prompt: text.clone(),
                text,
            };
        }
        if BACKCHANNEL_RE.is_match(&text) {
            return ClassifiedTurn {
                mode: TurnMode::Backchannel,
                prompt: text.clone(),
                text,
            };
        }
        let fresh = self
            .last_at
            .map(|t| t.elapsed() <= self.followup_window)
            .unwrap_or(false);
        if fresh {
            if let Some(prev) = &self.interrupted_spoken {
                let state = if self.interrupted_receipts > 0 {
                    format!(
                        "已收到 {} 次工具回执，动作效果仍须核验",
                        self.interrupted_receipts
                    )
                } else {
                    "尚未派发桌面操作".to_string()
                };
                let prompt = format!(
                    "[语音改口上下文：上一条被打断的指令是「{}」，当时状态：「{}」。请以最新指令为准调整操作，不要重复已被否定的部分。]\n{}",
                    prev, state, text
                );
                return ClassifiedTurn {
                    mode: TurnMode::Steer,
                    text,
                    prompt,
                };
            }
            if STEER_PREFIX_RE.is_match(&text) {
                if let Some(prev) = &self.last_spoken {
                    let prompt = format!(
                        "[上下文：上一条指令是「{}」。请按最新要求修正或续做。]\n{}",
                        prev, text
                    );
                    return ClassifiedTurn {
                        mode: TurnMode::Followup,
                        text,
                        prompt,
                    };
                }
            }
        }
        ClassifiedTurn {
            mode: TurnMode::New,
            prompt: text.clone(),
            text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_cancel_steer_and_new() {
        let mut t = TurnTracker::new(30_000);
        assert_eq!(t.classify("算了，不用了。").mode, TurnMode::New);
        assert_eq!(t.classify("算了").mode, TurnMode::Cancel);
        assert_eq!(t.classify("停下！").mode, TurnMode::Cancel);
        t.begin("打开记事本");
        t.receipt();
        t.interrupt();
        let s = t.classify("改成打开计算器");
        assert_eq!(s.mode, TurnMode::Steer);
        assert!(s.prompt.contains("打开记事本"));
    }
}
