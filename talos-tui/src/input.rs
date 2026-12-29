mod filter;
mod params;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use talos_common::protocol::messages::Request;
use talos_common::protocol::types::LOGGER_LEVELS;
use tokio::sync::mpsc;

use crate::state::{
    AppState, FilterTarget, JointFocus, LogLevel, Pane, StopCommand, StopNotice, Tab, node_fqn,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    Continue,
    Quit,
    /// Send this on the stop connection.
    Stop(StopCommand),
}

pub fn handle_key_event(
    state: &mut AppState,
    cmd_tx: &mpsc::UnboundedSender<Request>,
    key: KeyEvent,
) -> AppAction {
    // First, so it works in help, prompts and editors too.
    if is_ctrl(key, 's') {
        state.stop_clear_confirming = false;
        state.pose_confirming = false;
        return stop_action(state, StopCommand::Stop);
    }

    if state.stop_clear_confirming {
        state.stop_clear_confirming = false;
        return if key.code == KeyCode::Char('y') {
            stop_action(state, StopCommand::Clear)
        } else {
            AppAction::Continue
        };
    }

    if state.show_help {
        match key.code {
            KeyCode::Esc | KeyCode::Char('?') => state.show_help = false,
            KeyCode::Up => state.scroll_by("help", -1),
            KeyCode::Down => state.scroll_by("help", 1),
            KeyCode::PageUp => state.scroll_by("help", -10),
            KeyCode::PageDown => state.scroll_by("help", 10),
            KeyCode::Home => {
                state.scroll.borrow_mut().insert("help".into(), 0);
            }
            _ => {}
        }
        return AppAction::Continue;
    }

    if state.filter_prompt.is_some() {
        filter::handle_key(state, key);
        return AppAction::Continue;
    }

    if state.editing_joint {
        handle_joint_edit_key(state, cmd_tx, key);
        return AppAction::Continue;
    }

    if state.pose_confirming {
        handle_pose_confirmation_key(state, cmd_tx, key);
        return AppAction::Continue;
    }

    if state.editing_param {
        params::handle_edit_key(state, cmd_tx, key);
        return AppAction::Continue;
    }

    if state.observe_only && refuse_control_key(state, cmd_tx, key) {
        return AppAction::Continue;
    }

    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => AppAction::Quit,
        _ if is_ctrl(key, 'r') => {
            state.stop_clear_confirming = true;
            AppAction::Continue
        }
        KeyCode::Esc => {
            state.stop_notice = None;
            if state.active_tab == Tab::Log {
                state.log_expanded = false;
            } else {
                state.active_pane = Pane::Left;
            }
            AppAction::Continue
        }
        KeyCode::PageUp | KeyCode::PageDown => {
            let delta = if key.code == KeyCode::PageUp { -10 } else { 10 };
            if state.active_tab == Tab::Params && state.active_pane == Pane::Right {
                state.scroll_by("param-status", delta);
            } else {
                scroll_detail(state, delta);
            }
            AppAction::Continue
        }
        KeyCode::Char('i') if state.active_tab == Tab::Topics => {
            state.show_endpoints = !state.show_endpoints;
            state.active_pane = Pane::Right;
            AppAction::Continue
        }
        KeyCode::Char(' ') if state.active_tab == Tab::Log => {
            state.log_live = !state.log_live;
            if state.log_live {
                state.log_selected = 0;
                state.log_expanded = false;
            }
            AppAction::Continue
        }
        KeyCode::Char('q') => AppAction::Quit,
        KeyCode::Char('?') => {
            state.show_help = true;
            state.scroll.borrow_mut().insert("help".into(), 0);
            AppAction::Continue
        }
        KeyCode::Char('r') => {
            // The client treats `ListTopics` as "refresh the lists now".
            let _ = cmd_tx.send(Request::ListTopics);
            AppAction::Continue
        }
        KeyCode::Char('/') => {
            filter::open(state, FilterTarget::List);
            AppAction::Continue
        }
        KeyCode::Char('n') if state.active_tab == Tab::Log => {
            filter::open(state, FilterTarget::LogNode);
            AppAction::Continue
        }
        KeyCode::Char('1') => {
            state.active_tab = Tab::Topics;
            AppAction::Continue
        }
        KeyCode::Char('2') => {
            state.active_tab = Tab::Nodes;
            AppAction::Continue
        }
        KeyCode::Char('3') => {
            state.active_tab = Tab::Log;
            AppAction::Continue
        }
        KeyCode::Char('4') => {
            state.active_tab = Tab::Joints;
            AppAction::Continue
        }
        KeyCode::Char('5') => {
            state.active_tab = Tab::Params;
            AppAction::Continue
        }
        KeyCode::Tab | KeyCode::BackTab => {
            state.active_pane = match state.active_pane {
                Pane::Left => Pane::Right,
                Pane::Right => Pane::Left,
            };
            AppAction::Continue
        }
        KeyCode::Up => {
            handle_up(state);
            AppAction::Continue
        }
        KeyCode::Down => {
            handle_down(state);
            AppAction::Continue
        }
        KeyCode::Left => {
            handle_left(state);
            AppAction::Continue
        }
        KeyCode::Right => {
            handle_right(state);
            AppAction::Continue
        }
        KeyCode::Enter if state.active_tab == Tab::Params => {
            params::load_for_selected(state, cmd_tx);
            AppAction::Continue
        }
        KeyCode::Enter => {
            handle_enter(state);
            AppAction::Continue
        }
        KeyCode::Char('f') if state.active_tab == Tab::Log => {
            cycle_log_severity_filter(state);
            AppAction::Continue
        }
        KeyCode::Char('l') if state.active_tab == Tab::Nodes => {
            load_logger_level(state, cmd_tx);
            AppAction::Continue
        }
        KeyCode::Char('L') if state.active_tab == Tab::Nodes => {
            cycle_logger_level(state, cmd_tx);
            AppAction::Continue
        }
        KeyCode::Char('s') if state.active_tab == Tab::Topics => {
            handle_topic_subscription_toggle(state, cmd_tx);
            AppAction::Continue
        }
        KeyCode::Char('j') if state.active_tab == Tab::Joints => {
            state.joint_focus = JointFocus::JointList;
            state.active_pane = Pane::Left;
            AppAction::Continue
        }
        KeyCode::Char('o') if state.active_tab == Tab::Joints => {
            state.joint_focus = JointFocus::PoseList;
            state.active_pane = Pane::Left;
            AppAction::Continue
        }
        KeyCode::Char('e')
            if state.active_tab == Tab::Joints && state.joint_focus == JointFocus::JointList =>
        {
            if !state.joints.is_empty() && !state.joint_pending {
                state.editing_joint = true;
                state.active_pane = Pane::Right;
                state.scroll.borrow_mut().insert("joint-detail".into(), 0);
                state.joint_input.clear();
                state.joint_input_error = None;
            }
            AppAction::Continue
        }
        KeyCode::Char('x')
            if state.active_tab == Tab::Joints && state.joint_focus == JointFocus::PoseList =>
        {
            if !state.poses.is_empty() && !state.joint_pending {
                state.pose_confirming = true;
            }
            AppAction::Continue
        }
        KeyCode::Char('e') if state.active_tab == Tab::Params => {
            params::begin_edit_selected(state);
            AppAction::Continue
        }
        _ => AppAction::Continue,
    }
}

/// For an observe-only client: say why a key that needs control does nothing.
/// False if `key` is not one. The agent refuses these requests anyway.
fn refuse_control_key(
    state: &mut AppState,
    cmd_tx: &mpsc::UnboundedSender<Request>,
    key: KeyEvent,
) -> bool {
    const REASON: &str = "this client may only observe";
    let status = Some(format!("error: {REASON}"));
    match (state.active_tab, key.code) {
        _ if is_ctrl(key, 'r') => {
            // The outcome of a stop, pending or shown, matters more than the reason.
            if !matches!(
                state.stop_notice,
                Some(
                    StopNotice::Sending(StopCommand::Stop)
                        | StopNotice::Latched { .. }
                        | StopNotice::NotConfirmed(StopCommand::Stop, _)
                )
            ) {
                state.stop_notice =
                    Some(StopNotice::NotConfirmed(StopCommand::Clear, REASON.into()));
            }
        }
        (Tab::Nodes, KeyCode::Char('L')) => {
            // The status is only shown beside a loaded level.
            load_logger_level(state, cmd_tx);
            state.logger_status = status;
        }
        (Tab::Joints, KeyCode::Char('e' | 'x')) => {
            state.joint_status = status;
            state.active_pane = Pane::Right;
        }
        (Tab::Params, KeyCode::Char('e')) => {
            state.param_status = status;
            state.active_pane = Pane::Right;
        }
        _ => return false,
    }
    true
}

fn is_ctrl(key: KeyEvent, c: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char(k) if k.eq_ignore_ascii_case(&c))
}

fn stop_action(state: &mut AppState, command: StopCommand) -> AppAction {
    if state.begin_stop_command(command) {
        AppAction::Stop(command)
    } else {
        AppAction::Continue
    }
}

fn handle_joint_edit_key(
    state: &mut AppState,
    cmd_tx: &mpsc::UnboundedSender<Request>,
    key: KeyEvent,
) {
    match key.code {
        KeyCode::PageUp => state.scroll_by("joint-detail", -1),
        KeyCode::PageDown => state.scroll_by("joint-detail", 1),
        KeyCode::Esc => {
            state.editing_joint = false;
            state.joint_input.clear();
            state.joint_input_error = None;
        }
        KeyCode::Enter => {
            handle_joint_input_submit(state, cmd_tx);
        }
        KeyCode::Backspace => {
            state.joint_input.pop();
            state.joint_input_error = None;
        }
        KeyCode::Char(c) if c.is_ascii_digit() || c == '.' || c == '-' => {
            state.joint_input.push(c);
            state.joint_input_error = None;
        }
        _ => {}
    }
}

fn handle_pose_confirmation_key(
    state: &mut AppState,
    cmd_tx: &mpsc::UnboundedSender<Request>,
    key: KeyEvent,
) {
    match key.code {
        KeyCode::Char('y') | KeyCode::Enter => {
            handle_pose_confirm(state, cmd_tx);
        }
        _ => {
            state.pose_confirming = false;
        }
    }
}

fn handle_topic_subscription_toggle(state: &mut AppState, cmd_tx: &mpsc::UnboundedSender<Request>) {
    if let Some(toggle) = state.prepare_selected_topic_subscription_toggle()
        && cmd_tx.send(toggle.request.clone()).is_err()
    {
        state.revert_topic_subscription_toggle(toggle);
    }
}

fn load_logger_level(state: &mut AppState, cmd_tx: &mpsc::UnboundedSender<Request>) {
    let Some(node) = state
        .filtered_nodes()
        .get(state.node_selected)
        .map(|n| node_fqn(n))
    else {
        return;
    };
    state.logger_node = Some(node.clone());
    state.logger_level = None;
    state.logger_status = None;
    let _ = cmd_tx.send(Request::GetLoggerLevel {
        node,
        logger: String::new(),
    });
}

/// Set the selected node's logger to the level after its current one
/// (DEBUG → INFO → … → FATAL → DEBUG; unknown or UNSET starts at DEBUG).
fn cycle_logger_level(state: &mut AppState, cmd_tx: &mpsc::UnboundedSender<Request>) {
    let Some(node) = state
        .filtered_nodes()
        .get(state.node_selected)
        .map(|n| node_fqn(n))
    else {
        return;
    };
    let current = if state.logger_node.as_deref() == Some(node.as_str()) {
        state.logger_level.unwrap_or(0)
    } else {
        0
    };
    let next = LOGGER_LEVELS[1..]
        .iter()
        .map(|(level, _)| *level)
        .find(|level| *level > current)
        .unwrap_or(LOGGER_LEVELS[1].0);
    let _ = cmd_tx.send(Request::SetLoggerLevel {
        node: node.clone(),
        logger: String::new(),
        level: next,
    });
    load_logger_level(state, cmd_tx);
}

fn handle_joint_input_submit(state: &mut AppState, cmd_tx: &mpsc::UnboundedSender<Request>) {
    let value: f64 = match state.joint_input.parse() {
        Ok(v) => v,
        Err(_) => {
            state.joint_input_error = Some("invalid number".into());
            return;
        }
    };
    if !value.is_finite() {
        state.joint_input_error = Some("enter a finite number".into());
        return;
    }

    if let Some(joint) = state.joints.get(state.joint_selected) {
        let (clamped, note) = match joint.info.limits {
            Some(ref limits) if value < limits.lower => (
                limits.lower,
                format!(" (clamped to lower limit {:.4})", limits.lower),
            ),
            Some(ref limits) if value > limits.upper => (
                limits.upper,
                format!(" (clamped to upper limit {:.4})", limits.upper),
            ),
            _ => (value, String::new()),
        };
        if cmd_tx
            .send(Request::SetJointPosition {
                joint: joint.info.name.clone(),
                position: clamped,
            })
            .is_err()
        {
            state.joint_input_error = Some("error: command channel closed".into());
            return;
        }
        state.joint_targets.insert(joint.info.name.clone(), clamped);
        state.joint_pending = true;
        state.joint_status = Some(format!("pending {} = {clamped:.4}{note}", joint.info.name));

        state.editing_joint = false;
        state.joint_input.clear();
    }
}

fn handle_pose_confirm(state: &mut AppState, cmd_tx: &mpsc::UnboundedSender<Request>) {
    if let Some(pose) = state.poses.get(state.pose_selected) {
        if cmd_tx
            .send(Request::ExecutePose {
                name: pose.name.clone(),
            })
            .is_err()
        {
            state.joint_status = Some("error: command channel closed".into());
        } else {
            state.joint_targets.extend(pose.positions.iter().cloned());
            state.joint_pending = true;
            state.joint_status = Some(format!("pending pose '{}'", pose.name));
        }
    }
    state.pose_confirming = false;
    state.active_pane = Pane::Right;
    state.scroll.borrow_mut().insert("joint-detail".into(), 0);
}

fn handle_up(state: &mut AppState) {
    if scroll_detail(state, -1) {
        return;
    }
    match state.active_tab {
        Tab::Topics => {
            if state.active_pane == Pane::Right {
                state.tree_move(-1);
            }
            if state.active_pane == Pane::Left && state.topic_selected > 0 {
                state.topic_selected -= 1;
            }
        }
        Tab::Nodes => {
            if state.active_pane == Pane::Left && state.node_selected > 0 {
                state.node_selected -= 1;
            }
        }
        Tab::Log => {
            state.log_live = false;
            if state.log_selected > 0 {
                state.log_selected -= 1;
            }
        }
        Tab::Joints => match state.joint_focus {
            JointFocus::JointList => {
                if state.joint_selected > 0 {
                    state.joint_selected -= 1;
                }
            }
            JointFocus::PoseList => {
                if state.pose_selected > 0 {
                    state.pose_selected -= 1;
                }
            }
        },
        Tab::Params => params::select_previous(state),
    }
}

fn handle_down(state: &mut AppState) {
    if scroll_detail(state, 1) {
        return;
    }
    match state.active_tab {
        Tab::Topics => {
            if state.active_pane == Pane::Right {
                state.tree_move(1);
            }
            if state.active_pane == Pane::Left
                && state.topic_selected + 1 < state.filtered_topic_names().len()
            {
                state.topic_selected += 1;
            }
        }
        Tab::Nodes => {
            if state.active_pane == Pane::Left
                && state.node_selected + 1 < state.filtered_nodes().len()
            {
                state.node_selected += 1;
            }
        }
        Tab::Log => {
            state.log_live = false;
            let filtered_count = state.filtered_log_entries().len();
            if state.log_selected + 1 < filtered_count {
                state.log_selected += 1;
            }
        }
        Tab::Joints => match state.joint_focus {
            JointFocus::JointList => {
                if state.joint_selected + 1 < state.joints.len() {
                    state.joint_selected += 1;
                }
            }
            JointFocus::PoseList => {
                if state.pose_selected + 1 < state.poses.len() {
                    state.pose_selected += 1;
                }
            }
        },
        Tab::Params => params::select_next(state),
    }
}

fn scroll_detail(state: &AppState, delta: i16) -> bool {
    let key = match state.active_tab {
        Tab::Topics if state.active_pane == Pane::Right && state.show_endpoints => {
            format!("qos:{}", state.selected_topic_name().unwrap_or_default())
        }
        Tab::Nodes if state.active_pane == Pane::Right => state.node_scroll_key(),
        Tab::Joints if state.active_pane == Pane::Right => "joint-detail".into(),
        Tab::Log if state.log_expanded => "log-message".into(),
        _ => return false,
    };
    state.scroll_by(&key, delta);
    true
}

fn handle_left(state: &mut AppState) {
    if state.active_tab == Tab::Topics && state.active_pane == Pane::Right && !state.show_endpoints
    {
        state.tree_toggle(Some(false));
    }
}

fn handle_right(state: &mut AppState) {
    if state.active_tab == Tab::Topics && state.active_pane == Pane::Right && !state.show_endpoints
    {
        state.tree_toggle(Some(true));
    }
}

fn handle_enter(state: &mut AppState) {
    match state.active_tab {
        Tab::Topics if state.active_pane == Pane::Right && !state.show_endpoints => {
            state.tree_toggle(None)
        }
        Tab::Topics | Tab::Nodes => state.active_pane = Pane::Right,
        Tab::Log => {
            state.log_expanded = !state.log_expanded;
            state.log_live = false;
            state.log_inspected = state
                .filtered_log_entries()
                .get(state.log_selected)
                .map(|e| (*e).clone());
            state.scroll.borrow_mut().insert("log-message".into(), 0);
        }
        _ => {}
    }
}

fn cycle_log_severity_filter(state: &mut AppState) {
    let levels = LogLevel::ALL_LEVELS;
    let idx = levels
        .iter()
        .position(|l| *l == state.log_severity_filter)
        .unwrap_or(0);
    state.log_severity_filter = levels[(idx + 1) % levels.len()];
    state.clamp_log_selection();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TopicSubscriptionState;
    use crossterm::event::KeyModifiers;
    use talos_common::protocol::messages::Response;
    use talos_common::protocol::types::{TopicInfo, TopicSub};

    #[test]
    fn clamped_joint_command_reports_clamp_until_agent_error() {
        use crate::state::JointData;
        use talos_common::protocol::types::{JointInfo, JointLimits, JointType};

        let mut state = AppState::default();
        state.joints.push(JointData {
            info: JointInfo {
                name: "elbow".into(),
                joint_type: JointType::Revolute,
                parent_link: "a".into(),
                child_link: "b".into(),
                limits: Some(JointLimits {
                    lower: -1.0,
                    upper: 1.0,
                    effort: 0.0,
                    velocity: 0.0,
                }),
            },
            position: None,
            velocity: None,
            effort: None,
        });
        state.joint_input = "5".into();
        let (tx, mut rx) = mpsc::unbounded_channel();
        handle_joint_input_submit(&mut state, &tx);

        assert!(matches!(
            rx.try_recv(),
            Ok(Request::SetJointPosition { position, .. }) if position == 1.0
        ));
        let status = state.joint_status.clone().unwrap();
        assert!(status.contains("clamped to upper limit"), "{status}");
        assert!(state.joint_pending);
        assert_eq!(state.joint_targets["elbow"], 1.0);
        assert_eq!(state.joints[0].position, None);

        state.handle_joint_command_response(Response::Ok("joint command published".into()));
        assert_eq!(
            state.joint_status,
            Some(status.replace("pending", "published"))
        );
        assert!(!state.joint_pending);

        state.handle_joint_command_response(Response::Error("joint publisher not ready".into()));
        assert_eq!(
            state.joint_status.as_deref(),
            Some("error: joint publisher not ready")
        );
        assert_eq!(state.param_status, None);
    }

    #[test]
    fn ctrl_s_stops_from_every_tab_prompt_and_editor() {
        use crate::state::{FilterPrompt, StopNotice};

        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let modes: [fn(&mut AppState); 7] = [
            |_| {},
            |s| s.show_help = true,
            |s| s.editing_joint = true,
            |s| s.pose_confirming = true,
            |s| s.editing_param = true,
            |s| s.stop_clear_confirming = true,
            |s| {
                s.filter_prompt = Some(FilterPrompt {
                    target: FilterTarget::List,
                    input: Default::default(),
                    previous: String::new(),
                })
            },
        ];
        for tab in Tab::ALL {
            for mode in modes {
                let mut state = AppState {
                    active_tab: tab,
                    joint_pending: true,
                    ..Default::default()
                };
                mode(&mut state);
                let action = handle_key_event(&mut state, &tx, ctrl('s'));
                assert_eq!(action, AppAction::Stop(StopCommand::Stop));
                assert_eq!(
                    state.stop_notice,
                    Some(StopNotice::Sending(StopCommand::Stop))
                );
                assert!(state.joint_cancelled);
                assert!(!state.pose_confirming && !state.stop_clear_confirming);
                // Holding the key down doesn't queue more.
                let action = handle_key_event(&mut state, &tx, ctrl('s'));
                assert_eq!(action, AppAction::Continue);
            }
        }
        // Nothing went to the main connection, such as a subscription toggle.
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn ctrl_r_clears_the_stop_only_after_y() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        let mut state = AppState::default();
        for (key, expected) in [
            (KeyCode::Enter, AppAction::Continue),
            (KeyCode::Char('q'), AppAction::Continue),
            (KeyCode::Char('y'), AppAction::Stop(StopCommand::Clear)),
        ] {
            assert_eq!(
                handle_key_event(&mut state, &tx, ctrl_r),
                AppAction::Continue
            );
            assert!(state.stop_clear_confirming);
            assert_eq!(handle_key_event(&mut state, &tx, key.into()), expected);
            assert!(!state.stop_clear_confirming);
        }
        // Plain `y` does nothing, and Ctrl-R no longer refreshes the lists.
        assert_eq!(
            handle_key_event(&mut state, &tx, KeyCode::Char('y').into()),
            AppAction::Continue
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn observe_only_client_can_stop_but_not_change_anything() {
        use talos_common::protocol::types::{NodeInfo, ParamInfo, ParamValue, PoseInfo, Role};

        let (tx, mut rx) = mpsc::unbounded_channel();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let plain = |c| KeyEvent::from(KeyCode::Char(c));
        let state = |observe_only, active_tab, joint_focus| {
            let mut state = AppState {
                observe_only,
                active_tab,
                joint_focus,
                active_pane: Pane::Right,
                nodes: vec![NodeInfo {
                    name: "foo".into(),
                    namespace: "/".into(),
                    publishers: vec![],
                    subscribers: vec![],
                    services: vec![],
                }],
                poses: vec![PoseInfo {
                    name: "home".into(),
                    positions: vec![],
                }],
                parameters: vec![ParamInfo {
                    name: "gain".into(),
                    value: ParamValue::Integer(1),
                    descriptor: Default::default(),
                }],
                ..Default::default()
            };
            state.update_joints_from_urdf(
                "<robot name='r'><link name='a'/><link name='b'/>\
                 <joint name='j' type='continuous'><parent link='a'/><child link='b'/></joint></robot>",
            );
            state
        };

        for (tab, focus, key) in [
            (Tab::Topics, JointFocus::JointList, ctrl('r')),
            (Tab::Nodes, JointFocus::JointList, plain('L')),
            (Tab::Joints, JointFocus::JointList, plain('e')),
            (Tab::Joints, JointFocus::PoseList, plain('x')),
            (Tab::Params, JointFocus::JointList, plain('e')),
        ] {
            for observe_only in [true, false] {
                let mut s = state(observe_only, tab, focus);
                assert_eq!(handle_key_event(&mut s, &tx, key), AppAction::Continue);
                let sent = std::iter::from_fn(|| rx.try_recv().ok())
                    .filter(|r| r.required_role() == Role::Control)
                    .count()
                    > 0;
                let started = sent
                    || s.stop_clear_confirming
                    || s.editing_joint
                    || s.pose_confirming
                    || s.editing_param;
                assert_eq!(started, !observe_only, "{key:?}");
                let shown = [&s.logger_status, &s.joint_status, &s.param_status]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .chain(s.stop_notice.as_ref().map(ToString::to_string))
                    .any(|m| m.contains("may only observe"));
                assert_eq!(shown, observe_only, "{key:?}");
            }
        }

        let mut s = state(true, Tab::Topics, JointFocus::JointList);
        assert_eq!(
            handle_key_event(&mut s, &tx, ctrl('s')),
            AppAction::Stop(StopCommand::Stop)
        );
    }

    #[test]
    fn observe_only_ctrl_r_keeps_a_pending_stop_so_its_failure_shows() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut state = AppState {
            observe_only: true,
            ..Default::default()
        };
        handle_key_event(&mut state, &tx, ctrl('s'));
        handle_key_event(&mut state, &tx, ctrl('r'));
        state.finish_stop_command(StopCommand::Stop, Err("no reply".into()));
        assert_eq!(
            state.stop_notice,
            Some(StopNotice::NotConfirmed(
                StopCommand::Stop,
                "no reply".into()
            ))
        );
    }

    #[test]
    fn observe_only_ctrl_r_keeps_a_shown_stop_outcome() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        for outcome in [
            StopNotice::Latched {
                hold_published: false,
                detail: "hold NOT published".into(),
            },
            StopNotice::NotConfirmed(StopCommand::Stop, "no reply".into()),
        ] {
            let mut state = AppState {
                observe_only: true,
                stop_notice: Some(outcome.clone()),
                ..Default::default()
            };
            handle_key_event(&mut state, &tx, ctrl_r);
            assert_eq!(state.stop_notice, Some(outcome));
        }
    }

    #[test]
    fn logger_level_cycles_and_wraps() {
        use talos_common::protocol::types::NodeInfo;

        let mut state = AppState {
            active_tab: Tab::Nodes,
            nodes: vec![NodeInfo {
                name: "foo".into(),
                namespace: "/ns".into(),
                publishers: Vec::new(),
                subscribers: Vec::new(),
                services: Vec::new(),
            }],
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let shift_l = KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT);

        for (current, expected) in [(None, 10), (Some(10), 20), (Some(50), 10)] {
            state.logger_node = Some("/ns/foo".into());
            state.logger_level = current;
            handle_key_event(&mut state, &tx, shift_l);
            assert!(matches!(
                rx.try_recv(),
                Ok(Request::SetLoggerLevel { node, level, .. }) if node == "/ns/foo" && level == expected
            ));
            assert!(matches!(rx.try_recv(), Ok(Request::GetLoggerLevel { .. })));
        }

        state.handle_logger_response(Response::Error("no logger services".into()));
        assert_eq!(
            state.logger_status.as_deref(),
            Some("error: no logger services")
        );
        assert_eq!(state.param_status, None);
    }

    #[test]
    fn logger_level_targets_selected_row_of_filtered_nodes() {
        use talos_common::protocol::types::NodeInfo;

        let node = |name: &str| NodeInfo {
            name: name.into(),
            namespace: "/".into(),
            publishers: Vec::new(),
            subscribers: Vec::new(),
            services: Vec::new(),
        };
        let mut state = AppState {
            active_tab: Tab::Nodes,
            nodes: vec![node("lidar"), node("cam")],
            node_filter: "cam".into(),
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::unbounded_channel();

        handle_key_event(&mut state, &tx, KeyEvent::from(KeyCode::Char('l')));
        assert!(matches!(
            rx.try_recv(),
            Ok(Request::GetLoggerLevel { node, .. }) if node == "/cam"
        ));
    }

    fn topic(name: &str, type_name: &str) -> TopicInfo {
        TopicInfo {
            name: name.into(),
            type_name: type_name.into(),
            publisher_count: 1,
            subscriber_count: 0,
        }
    }

    #[test]
    fn filter_prompt_captures_global_keys_and_clamps_selection() {
        let mut state = AppState::default();
        state.handle_response(Response::TopicList(vec![
            topic("/camera", "sensor_msgs/msg/Image"),
            topic("/lidar", "sensor_msgs/msg/LaserScan"),
            topic("/odom", "nav_msgs/msg/Odometry"),
        ]));
        state.topic_selected = 2;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let press = |state: &mut AppState, code| {
            handle_key_event(state, &cmd_tx, KeyEvent::new(code, KeyModifiers::NONE))
        };

        press(&mut state, KeyCode::Char('/'));
        for c in "q2?".chars() {
            assert_eq!(press(&mut state, KeyCode::Char(c)), AppAction::Continue);
        }
        assert_eq!(state.active_tab, Tab::Topics);
        assert_eq!(state.topic_filter, "q2?");
        assert!(!state.show_help);
        assert_eq!(state.topic_selected, 0);

        press(&mut state, KeyCode::Esc);
        press(&mut state, KeyCode::Char('/'));
        for c in "LID".chars() {
            press(&mut state, KeyCode::Char(c));
        }
        press(&mut state, KeyCode::Enter);
        assert_eq!(state.topic_filter, "LID");
        assert_eq!(state.selected_topic_name().as_deref(), Some("/lidar"));
    }

    #[test]
    fn log_node_prompt_sets_clears_and_clamps() {
        use crate::state::LogEntry;

        let entry = |node: &str| LogEntry {
            timestamp: String::new(),
            level: "INFO".into(),
            node: node.into(),
            message: "m".into(),
        };
        let mut state = AppState {
            active_tab: Tab::Log,
            log_entries: ["/lidar", "/camera", "/lidar"].map(entry).into(),
            log_selected: 2,
            log_search: "m".into(),
            ..Default::default()
        };
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let press = |state: &mut AppState, code| {
            handle_key_event(state, &cmd_tx, KeyEvent::new(code, KeyModifiers::NONE))
        };

        press(&mut state, KeyCode::Char('n'));
        for c in "CAM".chars() {
            press(&mut state, KeyCode::Char(c));
        }
        press(&mut state, KeyCode::Enter);
        assert_eq!(state.log_node_filter, "CAM");
        assert_eq!(state.log_search, "m", "node prompt leaves search alone");
        assert_eq!(state.filtered_log_entries().len(), 1);
        assert_eq!(state.log_selected, 0);

        press(&mut state, KeyCode::Char('n'));
        press(&mut state, KeyCode::Backspace);
        press(&mut state, KeyCode::Esc);
        assert_eq!(state.log_node_filter, "CAM");

        press(&mut state, KeyCode::Char('n'));
        for _ in 0..3 {
            press(&mut state, KeyCode::Backspace);
        }
        press(&mut state, KeyCode::Enter);
        assert_eq!(state.log_node_filter, "");
        assert_eq!(state.filtered_log_entries().len(), 3);
    }

    #[test]
    fn failed_send_reverts_topic_toggle_state() {
        let mut state = AppState::default();
        state.handle_response(Response::TopicList(vec![topic(
            "/camera",
            "sensor_msgs/msg/Image",
        )]));
        state.handle_response(Response::Subscribed {
            topics: vec![TopicSub {
                topic: "/camera".into(),
                type_name: "sensor_msgs/msg/Image".into(),
            }],
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_rx);

        assert_eq!(
            handle_key_event(
                &mut state,
                &cmd_tx,
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            ),
            AppAction::Continue
        );

        assert!(state.desired_subscriptions.contains("/camera"));
        assert_eq!(
            state.topics["/camera"].subscription,
            TopicSubscriptionState::Subscribed
        );
        assert_eq!(state.topics["/camera"].subscription_error, None);
    }
}
