use regex::Regex;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

static CANCEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:停|停下|停止|停一下|先停一下|别动|别动了|别做了|算了|算了吧|取消|不用了|不要了|stop|cancel|never\s*mind|abort)[，,\s、]*){1,3}[。，！!.\s]*$").unwrap()
});
static SLEEP_VOICE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:好的|好|行|好了|行了|嗯|停|停下|先停一下|算了)[，,\s、]+)?(?:(?:结束|退出|关闭|停止|关掉|停掉)(?:语音控制|语音模式|语音|监听|录音)|语音(?:退出|结束|休眠|待命|关闭|停止)|(?:先|暂时|好了|行了)(?:不用了|不需要了|退下|退下吧|休息|休息吧|待命|待命吧)|(?:不用听了|别听了|别监听了|闭麦|关麦|静音吧|进入待命|待命吧|待命|进入休眠|休眠吧|休眠|去休息吧|休息吧|退下吧)|(?:stop\s+listening|end\s+voice(?:\s+control)?|exit\s+voice(?:\s+control)?|voice\s+off|go\s+to\s+sleep|sleep\s+mode|standby|mute\s+mic))[，,\s]*(?:谢谢|吧|啦|了)?[。，！!.\s]*$").unwrap()
});
static BACKCHANNEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:嗯|嗯嗯|哦|哦哦|好|好的|好吧|行|行吧|可以|对|对的|明白|知道了|ok|okay|yes|yeah|uh\s*huh)[。，！!.\s]*$")
        .unwrap()
});
static STEER_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:不对|不是|换一个|改为|改成|别|不要|先不|等等|等一下|actually|wait|no[,\s]|instead)",
    )
    .unwrap()
});
static FOLLOWUP_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:顺便|再帮我|然后|接着|把(?:它|这个|那个|刚才那个)|把它|也把|再把|also|then|and\s+close|close\s+it)",
    )
    .unwrap()
});

pub fn is_fast_cancel_text(raw: &str) -> bool {
    CANCEL_RE.is_match(raw.trim())
}

pub fn is_voice_sleep_text(raw: &str) -> bool {
    SLEEP_VOICE_RE.is_match(raw.trim())
}

pub fn is_backchannel_text(raw: &str) -> bool {
    BACKCHANNEL_RE.is_match(raw.trim())
}

pub fn is_steer_prefix_text(raw: &str) -> bool {
    STEER_PREFIX_RE.is_match(raw.trim())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnMode {
    New,
    Cancel,
    SleepVoice,
    Steer,
    Followup,
    Backchannel,
}

impl TurnMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Cancel => "cancel",
            Self::SleepVoice => "sleep_voice",
            Self::Steer => "steer",
            Self::Followup => "followup",
            Self::Backchannel => "backchannel",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClassifiedTurn {
    pub mode: TurnMode,
    pub text: String,
    pub prompt: String,
    pub interrupted_prev: Option<String>,
    pub interrupted_receipts: usize,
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

    pub fn set_active_receipts(&mut self, n: usize) {
        self.active_receipts = n;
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
        if SLEEP_VOICE_RE.is_match(&text) {
            return ClassifiedTurn {
                mode: TurnMode::SleepVoice,
                prompt: text.clone(),
                text,
                interrupted_prev: None,
                interrupted_receipts: 0,
            };
        }
        if CANCEL_RE.is_match(&text) {
            return ClassifiedTurn {
                mode: TurnMode::Cancel,
                prompt: text.clone(),
                text,
                interrupted_prev: None,
                interrupted_receipts: 0,
            };
        }
        if BACKCHANNEL_RE.is_match(&text) {
            return ClassifiedTurn {
                mode: TurnMode::Backchannel,
                prompt: text.clone(),
                text,
                interrupted_prev: None,
                interrupted_receipts: 0,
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
                        "已收到 {} 次动作回执，桌面状态须按当前画面核验",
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
                    interrupted_prev: Some(prev.clone()),
                    interrupted_receipts: self.interrupted_receipts,
                };
            }
            if STEER_PREFIX_RE.is_match(&text) || FOLLOWUP_PREFIX_RE.is_match(&text) {
                if let Some(prev) = &self.last_spoken {
                    let reply_hint = self
                        .last_reply
                        .as_deref()
                        .filter(|r| !r.is_empty())
                        .map(|r| {
                            format!(
                                "，上一步结果：「{}」",
                                r.chars().take(60).collect::<String>()
                            )
                        })
                        .unwrap_or_default();
                    let prompt = format!(
                        "[上下文：上一条指令是「{}」{}。请按最新要求续做或修正。]\n{}",
                        prev, reply_hint, text
                    );
                    return ClassifiedTurn {
                        mode: TurnMode::Followup,
                        text,
                        prompt,
                        interrupted_prev: None,
                        interrupted_receipts: 0,
                    };
                }
            }
        }
        ClassifiedTurn {
            mode: TurnMode::New,
            prompt: text.clone(),
            text,
            interrupted_prev: None,
            interrupted_receipts: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_cancel_backchannel_steer_and_followup() {
        assert!(is_fast_cancel_text("停下"));
        assert!(is_fast_cancel_text("停别动了。"));
        assert!(is_fast_cancel_text("停，别动了！"));
        assert!(is_fast_cancel_text("算了，不用了。"));
        assert!(!is_fast_cancel_text("把记事本打开"));
        assert!(is_backchannel_text("好的。"));
        assert!(is_backchannel_text("嗯"));
        assert!(is_steer_prefix_text("不对，改成搜别的"));

        let mut t = TurnTracker::new(30_000);
        assert_eq!(t.classify("算了").mode, TurnMode::Cancel);
        assert_eq!(t.classify("停下！").mode, TurnMode::Cancel);
        t.begin("打开记事本");
        t.receipt();
        t.receipt();
        t.interrupt();
        let s = t.classify("改成打开计算器");
        assert_eq!(s.mode, TurnMode::Steer);
        assert_eq!(s.interrupted_receipts, 2);
        assert!(s.prompt.contains("2 次动作回执"));

        t.begin("切换到第二个标签页");
        t.complete("已切换。");
        let f = t.classify("顺便把它关掉");
        assert_eq!(f.mode, TurnMode::Followup);
        assert!(f.prompt.contains("切换到第二个标签页"));

        // Voice session exit commands must classify cleanly without hijacking app-close phrases
        for phrase in [
            "结束语音",
            "退出语音控制。",
            "好了，先不用了。",
            "休眠吧",
            "进入待命",
            "闭麦",
            "别听了",
            "stop listening",
            "go to sleep",
        ] {
            assert!(
                is_voice_sleep_text(phrase),
                "expected SleepVoice for {:?}",
                phrase
            );
            assert_eq!(t.classify(phrase).mode, TurnMode::SleepVoice);
        }
        for non_sleep in ["退出", "退出浏览器", "关闭记事本", "停下", "算了，不用了。"] {
            assert!(
                !is_voice_sleep_text(non_sleep),
                "must NOT classify {:?} as SleepVoice",
                non_sleep
            );
        }
    }
}
