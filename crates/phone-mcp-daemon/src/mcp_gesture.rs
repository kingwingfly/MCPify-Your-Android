//! The daemon owns the display turn for the entire path or double tap,
//! including cancellation after the MCP client disconnects.
use super::{
    ActCommit, ConnectionPermit, DaemonState, InputIntent, McpError, SwipeParams,
    gate::DeviceWindowState, input_error, preflight_act_on_display, validate_raw_tap_bounds,
};
use anyhow::{Result, ensure};
use phone_mcp_core::types::VdTouchAction as Touch;
use schemars::JsonSchema;
use serde::Deserialize;
use std::time::Duration;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

const MAX_VIA: usize = 32;
const FRAME_MS: u32 = 16;
const MIN_SEGMENT_MS: u32 = 8;
const LATE: Duration = Duration::from_millis(150);

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Waypoint {
    x: u32,
    y: u32,
    /// Arrival time from finger down, including the initial hold. Strictly
    /// increasing, at least 8 ms from adjacent points, before duration_ms.
    #[serde(default)]
    at_ms: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct Point {
    x: f32,
    y: f32,
    ms: u32,
}

impl Point {
    fn new(x: u32, y: u32, ms: u32) -> Self {
        Self {
            x: x as f32,
            y: y as f32,
            ms,
        }
    }

    fn distance(self, other: Self) -> f64 {
        f64::from(self.x - other.x).hypot(f64::from(self.y - other.y))
    }
}

#[derive(Debug)]
pub(super) struct Plan(Vec<Point>);

fn invalid(message: &'static str) -> McpError {
    McpError::invalid_params(message, None)
}

impl SwipeParams {
    // Stationary input, a short jitter, and an initial hold can all be
    // interpreted as a tap or long press by the app. Check both permissions.
    pub(super) fn may_tap(&self, dpi: u32) -> bool {
        let radius = dpi.max(160).saturating_mul(12).div_ceil(160);
        let near = |x: u32, y: u32| x.abs_diff(self.x1).max(y.abs_diff(self.y1)) <= radius;
        self.hold_ms > 0
            || (near(self.x2, self.y2) && self.via.iter().all(|p| near(p.x, p.y)))
            || self
                .via
                .first()
                .is_some_and(|p| near(p.x, p.y) && p.at_ms.is_some_and(|t| t >= 250))
    }

    pub(super) fn check_bounds(&self, id: u32, width: u32, height: u32) -> Result<(), McpError> {
        let check = |x, y| validate_raw_tap_bounds(id, x, y, width, height);
        check(self.x1, self.y1)?;
        check(self.x2, self.y2)?;
        for point in &self.via {
            check(point.x, point.y)?;
        }
        Ok(())
    }

    pub(super) fn plan(&self) -> Result<Option<Plan>, McpError> {
        if self.via.is_empty() && self.hold_ms == 0 {
            return Ok(None);
        }
        if self.via.len() > MAX_VIA || !(120..=4500).contains(&self.duration_ms) {
            return Err(invalid(
                "Use at most 32 via points and a total duration of 120 to 4500 ms",
            ));
        }
        let segments = self.via.len() as u32 + 1;
        let travel = self.duration_ms.saturating_sub(self.hold_ms);
        if travel < segments * MIN_SEGMENT_MS {
            return Err(invalid("Leave at least 8 ms per segment after hold_ms"));
        }
        let timed = self.via.iter().any(|p| p.at_ms.is_some());
        let start = Point::new(self.x1, self.y1, self.hold_ms);
        let mut points = vec![start];
        for p in &self.via {
            if timed && p.at_ms.is_none() {
                return Err(invalid(
                    "Provide at_ms on every via point or omit it on all",
                ));
            }
            points.push(Point::new(p.x, p.y, p.at_ms.unwrap_or_default()));
        }
        points.push(Point::new(self.x2, self.y2, self.duration_ms));
        let length = points.windows(2).map(|w| w[0].distance(w[1])).sum::<f64>();
        if length == 0.0 {
            return Err(invalid(
                "A swipe must move. Use tap with long_press_ms for a stationary press",
            ));
        }
        if !timed {
            // Cumulative distance gives a constant speed, except where we
            // must reserve one sample for a very short segment.
            let mut distance = 0.0;
            for i in 1..points.len() - 1 {
                distance += points[i - 1].distance(points[i]);
                let desired = self.hold_ms + (f64::from(travel) * distance / length).round() as u32;
                let latest = self.duration_ms - (segments - i as u32) * MIN_SEGMENT_MS;
                points[i].ms = desired.clamp(points[i - 1].ms + MIN_SEGMENT_MS, latest);
            }
        }
        if points
            .windows(2)
            .any(|p| p[1].ms.saturating_sub(p[0].ms) < MIN_SEGMENT_MS)
        {
            return Err(invalid(
                "at_ms must increase by at least 8 ms between hold_ms and duration_ms",
            ));
        }
        if self.hold_ms > 0 {
            points.insert(0, Point { ms: 0, ..start });
        }
        Ok(Some(Plan(points)))
    }
}

impl Plan {
    // Always visit the exact corners, including a reversal back to the origin.
    fn moves(&self) -> impl Iterator<Item = (Point, bool)> + '_ {
        self.0.windows(2).flat_map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            let steps = (b.ms - a.ms).div_ceil(FRAME_MS);
            (1..=steps).map(move |step| {
                if step == steps {
                    return (b, true);
                }
                let ms = a.ms + (b.ms - a.ms) * step / steps;
                let f = (ms - a.ms) as f32 / (b.ms - a.ms) as f32;
                (
                    Point {
                        x: a.x + (b.x - a.x) * f,
                        y: a.y + (b.y - a.y) * f,
                        ms,
                    },
                    false,
                )
            })
        })
    }
}

fn interrupted() -> McpError {
    McpError::invalid_request(
        "GESTURE_INTERRUPTED: part of the gesture may have executed. Inspect the display before continuing. Do not replay.",
        None,
    )
}

pub(super) enum Gesture {
    Swipe(Plan),
    DoubleTap { x: u32, y: u32 },
}

impl Gesture {
    pub(super) async fn run(
        self,
        state: &DaemonState,
        mut intent: InputIntent,
        window: &DeviceWindowState,
        access: ConnectionPermit,
        permit: ActCommit,
    ) -> Result<(), McpError> {
        let id = window.display_id;
        // Confirmation and slow window inspection stay outside the dispatch turn.
        let check_window = {
            let state = state.clone();
            let package = window.foreground_pkg.clone();
            let activity = window.foreground_activity.clone();
            let access = access.clone();
            async move || -> Result<()> {
                let current = preflight_act_on_display(&state, id, Some(&package)).await?;
                ensure!(current.foreground_activity == activity, "DISPLAY_CHANGED");
                access.check(&state)
            }
        };
        check_window().await.map_err(input_error)?;
        let turn = intent.commit(state).map_err(input_error)?;
        let periodic_check = check_window.clone();
        let (tx, rx) = tokio::sync::watch::channel(Instant::now());
        // A slow dumpsys must not stall the pointer or delay human takeover.
        // Dropping the sender or an expired observation blocks further motion.
        tokio::spawn(async move {
            tokio::select! {
                _ = tx.closed() => {},
                _ = async {
                    loop {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        if periodic_check().await.is_err() || tx.send(Instant::now()).is_err() {
                            break;
                        }
                    }
                } => {}
            }
        });
        let stop = CancellationToken::new();
        let _cancel_on_drop = stop.clone().drop_guard();
        let mut pointer = Pointer {
            state: state.clone(),
            id,
            intent,
            permit,
            stop,
            window: rx,
            last: None,
            pressed: false,
        };
        // An MCP timeout can drop the handler at any await. This task owns
        // both the pointer and the turn, and finishes an in-flight worker
        // exchange before cancelling. Never interleave a new DOWN with it.
        tokio::spawn(async move {
            let _turn = turn;
            let outcome = match self {
                Self::Swipe(plan) => pointer.play(&plan).await,
                Self::DoubleTap { x, y } => {
                    pointer
                        .double_tap(Point::new(x, y, 0), check_window())
                        .await
                }
            };
            match (outcome, pointer.last) {
                (Ok(()), _) => Ok(()),
                (Err(e), None) => Err(input_error(e)),
                // In the gap the first tap is already complete. Never send
                // an orphan CANCEL, or report that nothing was dispatched.
                (Err(_), Some(_)) if !pointer.pressed => Err(interrupted()),
                (Err(_), Some((point, generation))) => {
                    // Do not cancel another worker's display after a restart.
                    let _ = pointer
                        .send(Touch::Cancel, point, || {
                            ensure!(
                                generation == pointer.state.android.worker_generation(),
                                "DISPLAY_CHANGED"
                            );
                            Ok(())
                        })
                        .await;
                    Err(interrupted())
                }
            }
        })
        .await
        .map_err(|_| interrupted())?
    }
}

struct Pointer {
    state: DaemonState,
    id: u32,
    intent: InputIntent,
    permit: ActCommit,
    stop: CancellationToken,
    window: tokio::sync::watch::Receiver<Instant>,
    last: Option<(Point, u64)>,
    pressed: bool,
}

impl Pointer {
    fn check(&self) -> Result<()> {
        ensure!(!self.stop.is_cancelled(), "OPERATION_CANCELLED");
        self.permit.run(|| Ok(()))?;
        self.intent.check_held(&self.state)?;
        ensure!(
            self.window.has_changed().is_ok()
                && self.window.borrow().elapsed()
                    <= Duration::from_millis(crate::state::VD_GATE_CACHE_TTL_MS as u64),
            "DISPLAY_CHANGED"
        );
        Ok(())
    }

    async fn send(
        &self,
        action: Touch,
        p: Point,
        mut before: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(log) = self.state.test_vd_input_log.lock().as_mut() {
            before()?;
            log.push((self.id, format!("{action:?}")));
            return Ok(());
        }
        self.state
            .android
            .inject_touch_checked(self.id, action, p.x, p.y, &mut before)
            .await
    }

    async fn emit(&mut self, action: Touch, point: Point, latest: Option<Instant>) -> Result<()> {
        self.check()?;
        let mut submitted = None;
        let result = self
            .send(action, point, || {
                self.check()?;
                let generation = self.state.android.worker_generation();
                if let Some((_, original)) = self.last {
                    ensure!(original == generation, "DISPLAY_CHANGED");
                }
                if let Some(limit) = latest {
                    ensure!(Instant::now() <= limit, "GESTURE_INTERRUPTED");
                }
                submitted = Some((point, generation));
                Ok(())
            })
            .await;
        if submitted.is_some() {
            self.last = submitted;
            self.pressed = action != Touch::Up || result.is_err();
        }
        result
    }

    async fn double_tap(
        &mut self,
        point: Point,
        check_window: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        const PRESS: Duration = Duration::from_millis(32);
        const GAP: Duration = Duration::from_millis(80);
        // Bound the whole interval between DOWNs. A delayed second tap can
        // hit a different control. Check again inside the worker FIFO.
        let start = Instant::now();
        let limit = start + Duration::from_millis(240);
        self.emit(Touch::Down, point, Some(start + LATE)).await?;
        tokio::time::sleep(PRESS).await;
        self.emit(Touch::Up, point, Some(start + PRESS + LATE))
            .await?;
        let next = Instant::now() + GAP;
        // Verify the same foreground and window gates during the finger-up
        // gap. Neither approval nor an MCP round trip belongs in this gap.
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => anyhow::bail!("OPERATION_CANCELLED"),
            _ = sleep_until(limit) => anyhow::bail!("GESTURE_INTERRUPTED"),
            result = check_window => result?,
        }
        sleep_until(next).await;
        self.emit(Touch::Down, point, Some(limit)).await?;
        let up = Instant::now() + PRESS;
        sleep_until(up).await;
        self.emit(Touch::Up, point, Some(up + LATE)).await
    }

    async fn play(&mut self, plan: &Plan) -> Result<()> {
        self.emit(Touch::Down, plan.0[0], None).await?;
        let started = Instant::now();
        for (point, corner) in plan.moves() {
            let due = started + Duration::from_millis(point.ms.into());
            // A slow reply to the previous injection can leave many samples
            // overdue. Stop before skipping an entire stretch of the path.
            let now = Instant::now();
            ensure!(
                now.saturating_duration_since(due) <= LATE,
                "GESTURE_INTERRUPTED"
            );
            if !corner && now > due {
                continue;
            }
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => anyhow::bail!("OPERATION_CANCELLED"),
                _ = sleep_until(due) => {}
            }
            self.emit(Touch::Move, point, Some(due + LATE)).await?;
        }
        let end = *plan.0.last().unwrap();
        self.emit(
            Touch::Up,
            end,
            Some(started + Duration::from_millis(end.ms.into()) + LATE),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn swipe(via: Value) -> SwipeParams {
        serde_json::from_value(json!({
            "x1":0,"y1":5,"x2":400,"y2":5,"duration_ms":1200,"via":via
        }))
        .unwrap()
    }

    #[test]
    fn preserves_legacy_calls_and_validates_the_whole_path() {
        let legacy: SwipeParams =
            serde_json::from_value(json!({"x1":1,"y1":2,"x2":3,"y2":4})).unwrap();
        assert!(legacy.plan().unwrap().is_none());
        assert!(legacy.may_tap(320));
        let mut drag = swipe(json!([]));
        assert!(!drag.may_tap(320));
        drag.hold_ms = 300;
        assert!(drag.may_tap(320));
        assert!(swipe(json!([])).plan().unwrap().is_none());
        let mut p = swipe(json!([{"x":400,"y":30}]));
        assert!(p.check_bounds(7, 401, 30).is_err());
        assert!(p.check_bounds(7, 401, 31).is_ok());
        p.hold_ms = u32::MAX;
        assert!(p.plan().is_err());
        for via in [
            json!(vec![json!({"x":16,"y":4}); 33]),
            json!([{"x":0,"y":0,"at_ms":50},{"x":2,"y":2}]),
            json!([{"x":0,"y":0,"at_ms":54},{"x":2,"y":2,"at_ms":53}]),
            json!([{"x":0,"y":0,"at_ms":1195}]),
            json!([{"x":0,"y":0,"at_ms":4294967295_u32}]),
        ] {
            assert!(swipe(via).plan().is_err());
        }
        let mut p = swipe(json!([{"x":0,"y":5}]));
        p.x2 = 0;
        assert!(p.plan().is_err());
        assert!(serde_json::from_value::<Waypoint>(json!({"x":1,"y":2,"display_id":0})).is_err());
    }

    #[test]
    fn constant_speed_holds_and_explicit_arrival_times_reach_each_corner() {
        let mut p = swipe(json!([{"x":100,"y":5}]));
        p.hold_ms = 200;
        let plan = p.plan().unwrap().unwrap();
        assert_eq!(
            plan.0.iter().map(|p| p.ms).collect::<Vec<_>>(),
            [0, 200, 450, 1200]
        );
        let mut p = swipe(json!([{"x":395,"y":5,"at_ms":300},{"x":0,"y":9,"at_ms":1000}]));
        p.hold_ms = 100;
        let plan = p.plan().unwrap().unwrap();
        let mut prev = 0;
        let mut corners = Vec::new();
        for (sample, corner) in plan.moves() {
            assert!((1..=16).contains(&(sample.ms - prev)));
            prev = sample.ms;
            assert!((0.0..=400.0).contains(&sample.x));
            if corner {
                corners.push((sample.x, sample.ms));
            }
        }
        assert_eq!(corners, [(0., 100), (395., 300), (0., 1000), (400., 1200)]);
    }

    fn log(state: &DaemonState) -> Vec<String> {
        state
            .test_vd_input_log
            .lock()
            .as_ref()
            .unwrap()
            .iter()
            .map(|(id, x)| {
                assert_eq!(*id, 7);
                x.clone()
            })
            .collect()
    }

    type Running = (
        tempfile::TempDir,
        DaemonState,
        tokio::task::JoinHandle<Result<(), McpError>>,
    );

    async fn start() -> Running {
        let plan = swipe(json!([{"x":100,"y":20}])).plan().unwrap().unwrap();
        begin(Gesture::Swipe(plan)).await
    }

    async fn begin(gesture: Gesture) -> Running {
        let (dir, state, mut display) = crate::actuation::tests::test_display();
        let mut clients = phone_mcp_core::config::AllowedClients::default();
        clients.add_pair(
            "fixture",
            &"ab".repeat(48),
            &"ac".repeat(48),
            Default::default(),
            None,
            None,
        );
        clients.save(&state.paths.allowed_clients_path).unwrap();
        display.owner = Some(clients.clients[1].scope().to_owned());
        let state = state.for_identity(display.owner.clone());
        state.insert_vd_entry(display).unwrap();
        let window = DeviceWindowState {
            display_id: 7,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: "example.clock".into(),
            foreground_activity: "example.clock/.Main".into(),
            visible_windows: vec![],
            flag_secure: false,
        };
        *state.test_window_states.lock() = Some([(7, window.clone())].into());
        *state.test_vd_input_log.lock() = Some(vec![]);
        let task_state = state.clone();
        let input = InputIntent::observe(&state, 7).unwrap();
        let token = CancellationToken::new();
        let permit = state.act_commit(token.clone()).unwrap();
        let access = ConnectionPermit::new(token, Some(clients.clients[1].clone()));
        let task = tokio::spawn(async move {
            gesture
                .run(&task_state, input, &window, access, permit)
                .await
        });
        for _ in 0..10 {
            if !log(&state).is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(log(&state), ["Down"]);
        (dir, state, task)
    }

    #[tokio::test(start_paused = true)]
    async fn double_tap_owns_one_turn_including_the_gap() {
        let (_dir, state, task) = begin(Gesture::DoubleTap { x: 44, y: 55 }).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(log(&state), ["Down", "Up"]);
        assert!(InputIntent::observe(&state, 7).is_err());
        task.await.unwrap().unwrap();
        assert_eq!(log(&state), ["Down", "Up", "Down", "Up"]);
        assert!(InputIntent::observe(&state, 7).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn double_tap_never_sends_a_late_or_retargeted_second_press() {
        for case in 0..4 {
            let (_dir, state, task) = begin(Gesture::DoubleTap { x: 44, y: 55 }).await;
            if case == 0 {
                state
                    .test_window_states
                    .lock()
                    .as_mut()
                    .unwrap()
                    .get_mut(&7)
                    .unwrap()
                    .foreground_activity = "example.clock/.Other".into();
            } else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                match case {
                    1 => {
                        let vd = state.active_vd(7).unwrap();
                        drop(state.human_turn(&vd).await.unwrap());
                    }
                    2 => tokio::time::advance(Duration::from_millis(400)).await,
                    _ => {
                        state.update_vd_dimensions(7, 960, 600, 280);
                    }
                }
            }
            let error = task.await.unwrap().unwrap_err();
            assert!(error.message.starts_with("GESTURE_INTERRUPTED"));
            assert_eq!(log(&state), ["Down", "Up"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn path_has_one_down_one_up_and_never_queues_a_second_agent() {
        let (_dir, state, task) = start().await;
        assert!(InputIntent::observe(&state, 7).is_err());
        task.await.unwrap().unwrap();
        let events = log(&state);
        assert_eq!(events.last().unwrap(), "Up");
        assert!(events.len() > 40 && events[1..events.len() - 1].iter().all(|s| s == "Move"));
        assert!(InputIntent::observe(&state, 7).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_pointer_is_cancelled_instead_of_jumping_ahead() {
        let (_dir, state, task) = start().await;
        tokio::time::advance(Duration::from_millis(250)).await;
        assert!(
            task.await
                .unwrap()
                .unwrap_err()
                .message
                .starts_with("GESTURE_INTERRUPTED")
        );
        assert_eq!(log(&state), ["Down", "Cancel"]);
    }

    #[tokio::test(start_paused = true)]
    async fn bubble_resize_cancels_only_on_change_and_preserves_display_identity() {
        use phone_mcp_core::ipc::VdResizePayload;
        let (_dir, state, task) = start().await;
        let original = state.active_vd(7).unwrap();
        let mut p = VdResizePayload {
            display_id: 7,
            width: 600,
            height: 960,
            attach_token: 1,
            ime_bottom: None,
        };
        state.for_identity(None).resize_bubble(p).await.unwrap();
        assert_eq!(log(&state), ["Down"]);
        p.width = 992;
        p.height = 1748;
        state.record_vd_gate_ok(7);
        state.for_identity(None).resize_bubble(p).await.unwrap();
        assert!(
            task.await
                .unwrap()
                .unwrap_err()
                .message
                .starts_with("GESTURE_INTERRUPTED")
        );
        assert_eq!(log(&state), ["Down", "Cancel", "Resize"]);
        assert!(!state.is_recent_vd_gate_ok(7));
        let current = state.active_vd(7).unwrap();
        assert_eq!(
            (current.width, current.height, current.dpi),
            (992, 1748, original.dpi)
        );
        assert_eq!(current.created_seq, original.created_seq);
        assert_eq!(current.app_epoch, original.app_epoch);
        assert_eq!(current.human_yield_until_ms, original.human_yield_until_ms);
        assert!(std::sync::Arc::ptr_eq(
            &original.input.turn,
            &current.input.turn
        ));
        let approved = InputIntent::observe(&state, 7).unwrap();
        state.for_identity(None).resize_bubble(p).await.unwrap();
        approved.verify(&state).unwrap();
        state.set_vd_human_lock(7, true).unwrap();
        p.width = 1748;
        p.height = 992;
        state.for_identity(None).resize_bubble(p).await.unwrap();
        assert!(state.active_vd(7).unwrap().human_locked);
        state.set_vd_human_lock(7, false).unwrap();
        assert!(approved.verify(&state).is_err());
        assert!(state.human_turn(&current).await.is_err());
        assert_eq!(log(&state), ["Down", "Cancel", "Resize", "Resize"]);
    }

    #[tokio::test(start_paused = true)]
    async fn human_acquires_the_turn_only_after_cancel_and_before_any_new_motion() {
        let (_dir, state, task) = start().await;
        let display = state.active_vd(7).unwrap();
        let began = Instant::now();
        let _human = state.human_turn(&display).await.unwrap();
        assert!(began.elapsed() <= Duration::from_millis(20));
        assert_eq!(log(&state), ["Down", "Cancel"]);
        let err = task.await.unwrap().unwrap_err();
        assert!(err.message.starts_with("GESTURE_INTERRUPTED"));
        let data = super::super::flow::with_recovery(err, false, None)
            .data
            .unwrap();
        assert_eq!(data["uncertain"], true);
        assert_eq!(data["auto_retry"], false);
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_request_and_policy_or_screen_changes_abort_without_up() {
        for case in 0..6 {
            let (_dir, state, task) = start().await;
            match case {
                0 => task.abort(),
                1 => {
                    state.set_vd_human_lock(7, true).unwrap();
                    state.set_vd_human_lock(7, false).unwrap();
                }
                2 => state.vds.write().get_mut(&7).unwrap().width += 1,
                3 => {
                    state
                        .test_window_states
                        .lock()
                        .as_mut()
                        .unwrap()
                        .get_mut(&7)
                        .unwrap()
                        .flag_secure = true
                }
                4 => state.set_kill_switch(phone_mcp_core::types::KillSwitch {
                    act_paused: true,
                    ..Default::default()
                }),
                _ => state.vds.write().get_mut(&7).unwrap().app_epoch += 1,
            }
            if case == 0 {
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                assert!(task.await.unwrap().is_err());
            }
            let entry = state.active_vd(7).unwrap();
            let _turn = entry.input.turn.lock().await;
            let events = log(&state);
            assert_eq!(events.last().unwrap(), "Cancel");
            assert!(events.iter().all(|s| s != "Up"));
            assert_eq!(events.iter().filter(|&s| s == "Cancel").count(), 1);
        }
    }
}
