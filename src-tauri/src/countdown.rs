//! 全局倒计时：`fullme -t <秒数>` 启动/重置，底部 24px 条显示剩余秒数。
//!
//! - 状态由 `Mutex` 保护（`deadline: Option<Instant>`，`None` 表示未传 `-t`）；
//! - 后台线程按秒对齐推送 `countdown-updated` 事件，到 0 后停在 0（不自动清除），
//!   直到下一次 `start` 重置；
//! - 全局唯一，不随页签切换变化；缩小模式下继续按真实时间流逝。
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter};

use crate::tabs;

/// 发给底部条前端的倒计时事件名
pub const COUNTDOWN_EVENT: &str = "countdown-updated";

/// 发给前端的倒计时快照
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CountdownSnapshot {
    /// 是否已通过 `-t` 启动过倒计时（false 时底部条为空）
    pub active: bool,
    /// 剩余秒数（向上取整；到 0 后钳制为 0 并保持）
    pub remaining_secs: u64,
}

struct State {
    deadline: Option<Instant>,
}

struct Timer {
    state: Mutex<State>,
    cv: Condvar,
}

fn timer() -> &'static Timer {
    static TIMER: OnceLock<Timer> = OnceLock::new();
    TIMER.get_or_init(|| Timer {
        state: Mutex::new(State { deadline: None }),
        cv: Condvar::new(),
    })
}

fn lock_state() -> MutexGuard<'static, State> {
    timer().state.lock().unwrap_or_else(|e| e.into_inner())
}

/// 剩余整秒数（向上取整，避免刚启动就从 N 跳到 N-1）
fn remaining_secs(deadline: Instant, now: Instant) -> u64 {
    let left = deadline.saturating_duration_since(now);
    let nanos = left.as_nanos();
    nanos.div_ceil(1_000_000_000) as u64
}

pub fn snapshot() -> CountdownSnapshot {
    let st = lock_state();
    match st.deadline {
        None => CountdownSnapshot {
            active: false,
            remaining_secs: 0,
        },
        Some(deadline) => CountdownSnapshot {
            active: true,
            remaining_secs: remaining_secs(deadline, Instant::now()),
        },
    }
}

fn emit(app: &AppHandle, snap: CountdownSnapshot) {
    if let Some(window) = tabs::main_window(app) {
        let _ = window.emit(COUNTDOWN_EVENT, snap);
    }
}

/// 启动 / 重置倒计时（全局唯一）
pub fn start(app: &AppHandle, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    {
        let mut st = lock_state();
        st.deadline = Some(deadline);
        timer().cv.notify_all();
    }
    // 立即推一次，避免前端等下一拍
    emit(
        app,
        CountdownSnapshot {
            active: true,
            remaining_secs: secs,
        },
    );
    flog!("fullme: [countdown] 开始倒计时 {secs}s");
}

/// 倒计时监听线程：每秒对齐推送一次，到 0 后停住等待重置
pub fn spawn_watch(app: AppHandle) {
    std::thread::spawn(move || {
        // 去重：仅在快照变化时推送（重置时 start 已立即推过一次，可能重复一次，无害）
        let mut last: Option<CountdownSnapshot> = None;
        loop {
            let t = timer();
            let st = lock_state();
            let now = Instant::now();
            let snap = match st.deadline {
                None => CountdownSnapshot {
                    active: false,
                    remaining_secs: 0,
                },
                Some(deadline) => CountdownSnapshot {
                    active: true,
                    remaining_secs: remaining_secs(deadline, now),
                },
            };
            if last != Some(snap) {
                last = Some(snap);
                drop(st);
                emit(&app, snap);
                continue;
            }
            // 计算下一次需要唤醒的时刻：
            // - 无倒计时 / 已到 0：无限等待，直到 start 重置时 notify
            // - 倒计时中：等到剩余秒数刚好减 1 的时刻
            let wait = match st.deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if deadline <= now || snap.remaining_secs == 0 {
                        None
                    } else {
                        let next_boundary = deadline
                            - Duration::from_secs(snap.remaining_secs.saturating_sub(1));
                        Some(next_boundary.saturating_duration_since(now))
                    }
                }
                None => None,
            };
            match wait {
                None => {
                    drop(t.cv.wait(st).unwrap_or_else(|e| e.into_inner()));
                }
                Some(dur) => {
                    drop(
                        t.cv
                            .wait_timeout(st, dur.max(Duration::from_millis(1)))
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                }
            }
        }
    });
}

/// 供前端初始化 / 校准底部倒计时条
#[tauri::command]
pub fn get_countdown() -> CountdownSnapshot {
    snapshot()
}
