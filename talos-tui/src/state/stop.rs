use super::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCommand {
    Stop,
    Clear,
}

/// What came of the last stop or clear sent from this TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopNotice {
    Sending(StopCommand),
    Latched {
        hold_published: bool,
        detail: String,
    },
    Cleared,
    NotConfirmed(StopCommand, String),
}

impl std::fmt::Display for StopNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sending(StopCommand::Stop) => write!(f, "Stop sent, NOT confirmed yet"),
            Self::Sending(StopCommand::Clear) => write!(f, "Clear sent, NOT confirmed yet"),
            Self::Latched { detail, .. } => write!(f, "Agent confirmed the latch; {detail}"),
            Self::Cleared => write!(f, "Agent confirmed the clear"),
            Self::NotConfirmed(StopCommand::Stop, e) => {
                write!(f, "Stop NOT confirmed, Ctrl-S retries: {e}")
            }
            Self::NotConfirmed(StopCommand::Clear, e) => write!(f, "Clear NOT confirmed: {e}"),
        }
    }
}

impl AppState {
    /// Note a stop or clear on its way. False if the same one still is.
    pub fn begin_stop_command(&mut self, command: StopCommand) -> bool {
        if command == StopCommand::Stop {
            self.cancel_queued_joint_command();
        }
        let sending = StopNotice::Sending(command);
        if self.stop_notice.as_ref() == Some(&sending) {
            return false;
        }
        self.stop_notice = Some(sending);
        true
    }

    /// The agent's reply to a stop or clear, or why there was none.
    pub fn finish_stop_command(
        &mut self,
        command: StopCommand,
        result: Result<StopNotice, String>,
    ) {
        self.stop_latched = result.is_ok().then_some(command == StopCommand::Stop);
        // Unless a newer command is already on its way.
        if self.stop_notice == Some(StopNotice::Sending(command)) {
            self.stop_notice =
                Some(result.unwrap_or_else(|e| StopNotice::NotConfirmed(command, e)));
        }
    }

    /// The polled state; `None` if the poll failed. Drops a notice that another
    /// client's stop or clear has made untrue.
    pub fn set_stop_latched(&mut self, latched: Option<bool>) {
        self.stop_latched = latched;
        if latched == Some(true) {
            self.cancel_queued_joint_command();
        }
        if matches!(
            (&self.stop_notice, latched),
            (Some(StopNotice::Latched { .. }), Some(false))
                | (Some(StopNotice::Cleared), Some(true))
        ) {
            self.stop_notice = None;
        }
    }

    /// A joint command may still wait behind a slow request. Sent after the stop
    /// is cleared, it would start a new control session and move the robot.
    fn cancel_queued_joint_command(&mut self) {
        self.joint_cancelled |= self.joint_pending;
    }
}
