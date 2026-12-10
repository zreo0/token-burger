use std::collections::VecDeque;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use tauri::{AppHandle, Manager};

use super::{tip_window, AgentBehaviorEvent, AgentBehaviorKind, BehaviorTip};

const MAX_QUEUE_LEN: usize = 10;
const MAIN_TRAY_ID: &str = "main";
const RUN_COMPLETED_CONFIRM_MS: u64 = 2_000;

/// 行为提示队列的展示状态
#[derive(Debug, Default)]
pub struct BehaviorQueue {
    current: Option<BehaviorTip>,
    queue: VecDeque<BehaviorTip>,
    pending_completions: VecDeque<BehaviorTip>,
}

impl BehaviorQueue {
    /// 处理一个行为事件并返回当前展示状态
    pub fn handle_event(&mut self, event: AgentBehaviorEvent) -> Option<BehaviorTip> {
        match event.kind {
            AgentBehaviorKind::TurnStarted => {
                self.remove_turn(&event);
            }
            AgentBehaviorKind::PermissionResolved => {
                self.remove_request(&event, AgentBehaviorKind::PermissionRequested);
            }
            AgentBehaviorKind::QuestionResolved => {
                self.remove_request(&event, AgentBehaviorKind::QuestionRequested);
            }
            AgentBehaviorKind::RunCompleted => {
                self.remove_turn(&event);
                self.upsert_pending_completion(event.into());
            }
            AgentBehaviorKind::RunFailed | AgentBehaviorKind::RunAborted => {
                self.remove_turn(&event);
                self.upsert_tip(event.into());
            }
            AgentBehaviorKind::PermissionRequested
            | AgentBehaviorKind::QuestionRequested
            | AgentBehaviorKind::ToolError => {
                self.upsert_tip(event.into());
            }
        }

        self.current.clone()
    }

    /// 确认待展示的完成提醒并返回当前展示状态
    pub fn confirm_pending_completion(&mut self, key: &str) -> Option<BehaviorTip> {
        let Some(index) = self
            .pending_completions
            .iter()
            .position(|tip| tip.key == key)
        else {
            return self.current.clone();
        };

        let Some(tip) = self.pending_completions.remove(index) else {
            return self.current.clone();
        };

        self.upsert_tip(tip);
        self.current.clone()
    }

    /// 手动或自动关闭当前提示并返回下一条
    pub fn close_current(&mut self) -> Option<BehaviorTip> {
        self.current = self.queue.pop_front();
        self.current.clone()
    }

    /// 按 key 关闭提示，用于自动隐藏计时器精确命中
    pub fn close_key(&mut self, key: &str) -> Option<BehaviorTip> {
        if self.current.as_ref().is_some_and(|tip| tip.key == key) {
            return self.close_current();
        }

        self.queue.retain(|tip| tip.key != key);
        self.current.clone()
    }

    /// 读取当前提示
    #[cfg(test)]
    pub fn current(&self) -> Option<BehaviorTip> {
        self.current.clone()
    }

    /// 读取待确认完成提醒数量
    #[cfg(test)]
    pub fn pending_completion_count(&self) -> usize {
        self.pending_completions.len()
    }

    /// 清空所有提示
    pub fn clear(&mut self) {
        self.current = None;
        self.queue.clear();
        self.pending_completions.clear();
    }

    fn upsert_tip(&mut self, tip: BehaviorTip) {
        if self
            .current
            .as_ref()
            .is_some_and(|current| current.key == tip.key)
        {
            self.current = Some(tip);
            return;
        }

        if let Some(existing) = self
            .queue
            .iter_mut()
            .find(|existing| existing.key == tip.key)
        {
            *existing = tip;
            return;
        }

        if self.current.is_none() {
            self.current = Some(tip);
            return;
        }

        self.queue.push_back(tip);
        while self.queue.len() > MAX_QUEUE_LEN {
            self.queue.pop_front();
        }
    }

    fn upsert_pending_completion(&mut self, tip: BehaviorTip) {
        if let Some(existing) = self
            .pending_completions
            .iter_mut()
            .find(|existing| existing.key == tip.key)
        {
            *existing = tip;
            return;
        }

        self.pending_completions.push_back(tip);
        while self.pending_completions.len() > MAX_QUEUE_LEN {
            self.pending_completions.pop_front();
        }
    }

    /// 清理轮次变化后不再有效的提醒
    fn remove_turn(&mut self, event: &AgentBehaviorEvent) {
        // 仅 V2 数据库轮次事件按会话清理，V1 完成提醒各自确认
        let is_opencode_v2 = event.agent_name == "opencode"
            && event
                .turn_id
                .as_deref()
                .is_some_and(|id| id.starts_with("opencode-v2:"));

        self.remove_matching(|tip| {
            if tip.agent_name != event.agent_name || tip.session_id != event.session_id {
                return false;
            }

            if is_opencode_v2 {
                return match tip.kind {
                    AgentBehaviorKind::RunCompleted => true,
                    AgentBehaviorKind::PermissionRequested
                    | AgentBehaviorKind::QuestionRequested => {
                        // API 快照独立于 DB 轮次事件，由快照撤销或断线时发出的 resolved 清理
                        tip.turn_id.is_some() || tip.call_id.is_none()
                    }
                    _ => false,
                };
            }

            event.kind == AgentBehaviorKind::TurnStarted
                || event.turn_id.is_none()
                || tip.turn_id == event.turn_id
        });
    }

    /// 按 Agent、会话、请求类型和请求 ID 移除已处理的提醒
    fn remove_request(&mut self, event: &AgentBehaviorEvent, request_kind: AgentBehaviorKind) {
        self.remove_matching(|tip| {
            tip.agent_name == event.agent_name
                && tip.session_id == event.session_id
                && tip.kind == request_kind
                && tip.call_id.is_some()
                && tip.call_id == event.call_id
        });
    }

    /// 先移除队列中过期的提醒，再补上下一条有效提醒
    fn remove_matching(&mut self, matches: impl Fn(&BehaviorTip) -> bool) {
        self.queue.retain(|tip| !matches(tip));
        self.pending_completions.retain(|tip| !matches(tip));
        if self.current.as_ref().is_some_and(matches) {
            self.current = self.queue.pop_front();
        }
    }
}

/// 行为提示分发器，负责后端队列与窗口展示
pub struct BehaviorDispatcher {
    app: AppHandle,
    queue: Mutex<BehaviorQueue>,
    tray_rect: Mutex<Option<tip_window::TrayRect>>,
}

impl BehaviorDispatcher {
    /// 创建新的行为提示分发器
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            queue: Mutex::new(BehaviorQueue::default()),
            tray_rect: Mutex::new(None),
        }
    }

    /// 缓存最近一次主托盘位置
    pub fn cache_tray_rect(&self, rect: &tauri::Rect) {
        if let Ok(mut cached) = self.tray_rect.lock() {
            *cached = Some(tip_window::TrayRect::from_tauri_rect(rect));
        }
    }

    /// 处理行为事件并同步提示窗口
    pub fn handle_event(&self, event: AgentBehaviorEvent) {
        let pending_completion_key = if event.kind == AgentBehaviorKind::RunCompleted {
            Some(event.key.clone())
        } else {
            None
        };
        {
            let Ok(mut queue) = self.queue.lock() else {
                return;
            };
            queue.handle_event(event);
        };

        self.sync_window();
        if let Some(key) = pending_completion_key {
            self.start_completion_confirm_timer(key);
        }
    }

    /// 关闭当前提示
    pub fn close_current(&self) {
        {
            let Ok(mut queue) = self.queue.lock() else {
                return;
            };
            queue.close_current();
        };

        self.sync_window();
    }

    /// 确认待展示的完成提醒
    pub fn confirm_pending_completion(&self, key: &str) {
        {
            let Ok(mut queue) = self.queue.lock() else {
                return;
            };
            queue.confirm_pending_completion(key);
        };

        self.sync_window();
    }

    /// 获取当前提示快照
    pub fn current_tip(&self) -> Option<BehaviorTip> {
        self.queue
            .lock()
            .ok()
            .and_then(|queue| queue.current.clone())
    }

    /// 清空提示队列并隐藏窗口
    pub fn clear(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.clear();
        }
        let _ = tip_window::hide_tip_window(&self.app);
    }

    fn close_key(&self, key: &str) {
        {
            let Ok(mut queue) = self.queue.lock() else {
                return;
            };
            queue.close_key(key);
        };

        self.sync_window();
    }

    /**
     * 将提示窗口与托盘位置访问调度到主线程，无返回值
     * 执行时读取最新队列，避免后台事件积压后展示过期提醒
     */
    fn sync_window(&self) {
        let app = self.app.clone();
        let _ = self.app.run_on_main_thread(move || {
            let Some(state) = app.try_state::<crate::commands::AppState>() else {
                return;
            };
            let dispatcher = &state.behavior;
            match dispatcher.current_tip() {
                Some(tip) => {
                    let rect = dispatcher.current_tray_rect();
                    if tip_window::show_tip_window(&app, rect, &tip).is_ok() {
                        dispatcher.start_auto_hide_timer(&tip);
                    }
                }
                None => {
                    let _ = tip_window::hide_tip_window(&app);
                }
            }
        });
    }

    fn current_tray_rect(&self) -> Option<tip_window::TrayRect> {
        if let Some(rect) = self.read_main_tray_rect() {
            return Some(rect);
        }

        self.tray_rect.lock().ok().and_then(|rect| *rect)
    }

    fn read_main_tray_rect(&self) -> Option<tip_window::TrayRect> {
        let rect = self.app.tray_by_id(MAIN_TRAY_ID)?.rect().ok().flatten()?;
        let rect = tip_window::TrayRect::from_tauri_rect(&rect);
        if let Ok(mut cached) = self.tray_rect.lock() {
            *cached = Some(rect);
        }

        Some(rect)
    }

    fn start_auto_hide_timer(&self, tip: &BehaviorTip) {
        let Some(timeout_ms) = tip.auto_hide_ms else {
            return;
        };
        let key = tip.key.clone();
        let app = self.app.clone();

        thread::spawn(move || {
            thread::sleep(Duration::from_millis(timeout_ms));
            let Some(state) = app.try_state::<crate::commands::AppState>() else {
                return;
            };
            state.behavior.close_key(&key);
        });
    }

    fn start_completion_confirm_timer(&self, key: String) {
        let app = self.app.clone();

        thread::spawn(move || {
            thread::sleep(Duration::from_millis(RUN_COMPLETED_CONFIRM_MS));
            let Some(state) = app.try_state::<crate::commands::AppState>() else {
                return;
            };
            state.behavior.confirm_pending_completion(&key);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(
        kind: AgentBehaviorKind,
        session_id: &str,
        turn_id: Option<&str>,
        call_id: Option<&str>,
    ) -> AgentBehaviorEvent {
        AgentBehaviorEvent::new(
            "codex",
            session_id,
            kind,
            "2026-06-01T10:00:00Z",
            turn_id.map(ToString::to_string),
            call_id.map(ToString::to_string),
            "summary",
        )
    }

    /// 构造带 V2 数据库事件 ID 或无轮次 ID 的 OpenCode 提醒事件
    fn opencode_event(
        kind: AgentBehaviorKind,
        session_id: &str,
        event_id: Option<&str>,
        call_id: Option<&str>,
    ) -> AgentBehaviorEvent {
        AgentBehaviorEvent::new(
            "opencode",
            session_id,
            kind,
            "2026-06-01T10:00:00Z",
            event_id.map(|id| format!("opencode-v2:{id}")),
            call_id.map(ToString::to_string),
            "summary",
        )
    }

    #[test]
    fn queues_multiple_sessions_and_keeps_one_current() {
        let mut queue = BehaviorQueue::default();
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "session-1",
            Some("turn-1"),
            Some("call-1"),
        ));
        let complete = event(
            AgentBehaviorKind::RunCompleted,
            "session-2",
            Some("turn-2"),
            None,
        );
        let complete_key = complete.key.clone();
        queue.handle_event(complete);

        assert_eq!(queue.current().unwrap().session_id, "session-1");
        assert_eq!(queue.queue.len(), 0);
        assert_eq!(queue.pending_completion_count(), 1);

        queue.confirm_pending_completion(&complete_key);

        assert_eq!(queue.queue.len(), 1);
        assert_eq!(queue.close_current().unwrap().session_id, "session-2");
    }

    #[test]
    fn drops_oldest_when_queue_exceeds_limit() {
        let mut queue = BehaviorQueue::default();
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "current",
            Some("turn-current"),
            Some("call-current"),
        ));

        for idx in 0..11 {
            queue.handle_event(event(
                AgentBehaviorKind::PermissionRequested,
                &format!("session-{idx}"),
                Some("turn"),
                Some("call"),
            ));
        }

        assert_eq!(queue.queue.len(), 10);
        assert_eq!(queue.queue.front().unwrap().session_id, "session-1");
    }

    #[test]
    fn turn_started_clears_only_same_session() {
        let mut queue = BehaviorQueue::default();
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "session-1",
            Some("turn-1"),
            Some("call-1"),
        ));
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "session-1",
            None,
            Some("call-without-turn"),
        ));
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "session-2",
            Some("turn-2"),
            Some("call-2"),
        ));

        queue.handle_event(event(
            AgentBehaviorKind::TurnStarted,
            "session-1",
            Some("turn-3"),
            None,
        ));

        assert_eq!(queue.current().unwrap().session_id, "session-2");
    }

    #[test]
    fn permission_resolved_removes_matching_call() {
        let mut queue = BehaviorQueue::default();
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "session-1",
            Some("turn-1"),
            Some("call-1"),
        ));
        queue.handle_event(event(
            AgentBehaviorKind::PermissionResolved,
            "session-1",
            Some("turn-1"),
            Some("call-1"),
        ));

        assert!(queue.current().is_none());
    }

    #[test]
    fn permission_resolved_can_match_without_turn_id() {
        let mut queue = BehaviorQueue::default();
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "session-1",
            Some("turn-1"),
            Some("call-1"),
        ));
        queue.handle_event(event(
            AgentBehaviorKind::PermissionResolved,
            "session-1",
            None,
            Some("call-1"),
        ));

        assert!(queue.current().is_none());
    }

    #[test]
    fn permission_resolved_matches_call_when_item_ids_differ() {
        let mut queue = BehaviorQueue::default();
        queue.handle_event(event(
            AgentBehaviorKind::PermissionRequested,
            "session-1",
            Some("fc-1"),
            Some("call-1"),
        ));
        queue.handle_event(event(
            AgentBehaviorKind::PermissionResolved,
            "session-1",
            Some("fco-1"),
            Some("call-1"),
        ));

        assert!(queue.current().is_none());
    }

    #[test]
    fn run_completed_waits_for_confirmation() {
        let mut queue = BehaviorQueue::default();
        let complete = event(
            AgentBehaviorKind::RunCompleted,
            "session-1",
            Some("turn-1"),
            None,
        );
        let key = complete.key.clone();

        queue.handle_event(complete);

        assert!(queue.current().is_none());
        assert_eq!(queue.pending_completion_count(), 1);

        queue.confirm_pending_completion(&key);

        assert_eq!(
            queue.current().unwrap().kind,
            AgentBehaviorKind::RunCompleted
        );
        assert_eq!(queue.pending_completion_count(), 0);
    }

    #[test]
    fn turn_started_cancels_pending_completion() {
        let mut queue = BehaviorQueue::default();
        let complete = event(
            AgentBehaviorKind::RunCompleted,
            "session-1",
            Some("turn-1"),
            None,
        );
        let key = complete.key.clone();

        queue.handle_event(complete);
        queue.handle_event(event(
            AgentBehaviorKind::TurnStarted,
            "session-1",
            Some("turn-2"),
            None,
        ));
        queue.confirm_pending_completion(&key);

        assert!(queue.current().is_none());
        assert_eq!(queue.pending_completion_count(), 0);
    }

    /// 同会话的 V1 完成提醒并存，重收同一轮只替换该轮提醒
    #[test]
    fn opencode_v1_completions_are_independent_by_turn() {
        let mut queue = BehaviorQueue::default();
        let [first, second] = ["message-1", "message-2"].map(|id| {
            AgentBehaviorEvent::new(
                "opencode",
                "session-1",
                AgentBehaviorKind::RunCompleted,
                "2026-06-01T10:00:00Z",
                Some(id.to_string()),
                None,
                "summary",
            )
        });

        queue.handle_event(first.clone());
        queue.handle_event(second.clone());
        assert_eq!(queue.pending_completion_count(), 2);
        let current = queue.confirm_pending_completion(&first.key).unwrap();
        assert_eq!(current.key, first.key);

        assert!(queue.handle_event(first.clone()).is_none());
        assert_eq!(queue.pending_completion_count(), 2);
        let current = queue.confirm_pending_completion(&second.key).unwrap();
        assert_eq!(current.key, second.key);
        queue.confirm_pending_completion(&first.key);
        assert_eq!(queue.close_current().unwrap().key, first.key);
        assert!(queue.close_current().is_none());
    }

    /// 授权和提问不共用请求身份，回复只消除对应的等待提醒
    #[test]
    fn opencode_resolution_targets_request_type_call_and_session() {
        use AgentBehaviorKind::*;

        let mut queue = BehaviorQueue::default();
        let permission = opencode_event(PermissionRequested, "session-1", None, Some("call-1"));
        let question = opencode_event(QuestionRequested, "session-1", None, Some("call-1"));
        let duplicate = opencode_event(
            QuestionRequested,
            "session-1",
            Some("event-id"),
            Some("call-1"),
        );
        let other_call = opencode_event(QuestionRequested, "session-1", None, Some("call-2"));
        let other_session = opencode_event(QuestionRequested, "session-2", None, Some("call-2"));
        assert_ne!(permission.key, question.key);
        assert_eq!(question.key, duplicate.key);

        for request in [
            permission,
            question.clone(),
            duplicate,
            other_call,
            other_session.clone(),
        ] {
            queue.handle_event(request);
        }
        assert_eq!(queue.queue.len(), 3);

        let current = queue
            .handle_event(opencode_event(
                PermissionResolved,
                "session-1",
                None,
                Some("call-1"),
            ))
            .unwrap();
        assert_eq!(current.key, question.key);
        assert_eq!(current.auto_hide_ms, None);

        queue.handle_event(opencode_event(
            QuestionResolved,
            "session-1",
            None,
            Some("call-2"),
        ));
        let current = queue
            .handle_event(opencode_event(
                QuestionResolved,
                "session-1",
                None,
                Some("call-1"),
            ))
            .unwrap();
        assert_eq!(current.key, other_session.key);
        assert!(queue.close_current().is_none());
    }

    /// DB 轮次事件清理旧完成和轮次请求，不撤销更早到达的 API 快照
    #[test]
    fn opencode_db_turn_boundaries_keep_api_waits_and_clear_stale_tips() {
        use AgentBehaviorKind::*;

        for kind in [TurnStarted, RunCompleted, RunFailed, RunAborted] {
            for confirmed in [false, true] {
                let mut queue = BehaviorQueue::default();
                let previous = opencode_event(RunCompleted, "session-1", Some("previous"), None);
                queue.handle_event(previous.clone());
                queue.handle_event(opencode_event(
                    PermissionRequested,
                    "session-1",
                    Some("previous-turn"),
                    Some("turn-permission"),
                ));
                queue.handle_event(opencode_event(
                    QuestionRequested,
                    "session-1",
                    Some("previous-turn"),
                    Some("turn-question"),
                ));
                let api_permission =
                    opencode_event(PermissionRequested, "session-1", None, Some("permission"));
                let api_question =
                    opencode_event(QuestionRequested, "session-1", None, Some("question"));
                queue.handle_event(api_permission.clone());
                queue.handle_event(api_question.clone());
                if confirmed {
                    queue.confirm_pending_completion(&previous.key);
                }
                let other_session =
                    opencode_event(PermissionRequested, "session-2", None, Some("permission"));
                queue.handle_event(other_session.clone());

                let boundary = opencode_event(kind.clone(), "session-1", Some("boundary"), None);
                let current = queue.handle_event(boundary.clone()).unwrap();
                assert_eq!(current.key, api_permission.key);

                queue.confirm_pending_completion(&previous.key);
                if kind == RunCompleted {
                    queue.confirm_pending_completion(&boundary.key);
                }

                let current = queue
                    .handle_event(opencode_event(
                        PermissionResolved,
                        "session-1",
                        None,
                        Some("permission"),
                    ))
                    .unwrap();
                assert_eq!(current.key, api_question.key);
                let current = queue
                    .handle_event(opencode_event(
                        QuestionResolved,
                        "session-1",
                        None,
                        Some("question"),
                    ))
                    .unwrap();
                assert_eq!(current.key, other_session.key);

                let next = queue.close_current();
                if kind == TurnStarted {
                    assert!(next.is_none());
                } else {
                    assert_eq!(next.unwrap().key, boundary.key);
                }
                assert!(queue.close_current().is_none());
                assert_eq!(queue.pending_completion_count(), 0);
            }
        }
    }

    /// API 等待中的两轮失败各自排队，按旧 key 关闭不会误伤新失败
    #[test]
    fn opencode_failures_from_distinct_events_keep_distinct_tips() {
        use AgentBehaviorKind::*;

        let mut queue = BehaviorQueue::default();
        let waiting = opencode_event(QuestionRequested, "session-1", None, Some("question"));
        let first = opencode_event(RunFailed, "session-1", Some("failure-1"), None);
        let second = opencode_event(RunFailed, "session-1", Some("failure-2"), None);
        assert_ne!(first.key, second.key);

        queue.handle_event(waiting.clone());
        queue.handle_event(first.clone());
        queue.handle_event(opencode_event(
            TurnStarted,
            "session-1",
            Some("new-turn"),
            None,
        ));
        let current = queue.handle_event(second.clone()).unwrap();
        assert_eq!(current.key, waiting.key);

        let current = queue
            .handle_event(opencode_event(
                QuestionResolved,
                "session-1",
                None,
                Some("question"),
            ))
            .unwrap();
        assert_eq!(current.key, first.key);
        assert!(current.auto_hide_ms.is_some());

        assert_eq!(queue.close_key(&first.key).unwrap().key, second.key);
        assert_eq!(queue.close_key(&first.key).unwrap().key, second.key);
    }
}
