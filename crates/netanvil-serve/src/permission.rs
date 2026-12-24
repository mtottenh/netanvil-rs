//! What clients may do.

use crate::Kind;

/// What a client needs for a route. Everything asks for permissions, and only the
/// table in [`Kind::permissions`] knows who has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    /// Read metrics: how fast a test is and how it goes, but not what it does.
    ReadMetrics,
    /// See tests with everything that is in them, their results, and the agents.
    ReadTests,
    /// Report the value of a signal by which the rate of a test is controlled.
    PushSignal,
    /// Submit tests, also with plugins.
    SubmitTest,
    /// Change, stop and cancel tests, whoever has submitted them.
    ControlAnyTest,
    /// Use an agent.
    DriveAgent,
}

impl Permission {
    /// What it lets somebody do, for people: these words follow "can".
    pub const fn what_for(self) -> &'static str {
        match self {
            Self::ReadMetrics => "read metrics",
            Self::ReadTests => "see all tests and everything in them",
            Self::PushSignal => "send signals that change the rate of a test",
            Self::SubmitTest => "submit tests and plugins",
            Self::ControlAnyTest => "change and stop all tests",
            Self::DriveAgent => "control every agent",
        }
    }

    /// Whether it is only for looking at something.
    pub(crate) const fn only_reads(self) -> bool {
        match self {
            Self::ReadMetrics | Self::ReadTests => true,
            Self::PushSignal | Self::SubmitTest | Self::ControlAnyTest | Self::DriveAgent => false,
        }
    }

    /// Whether it is for everything that happens at a service. Whoever has it must
    /// always be able to stop a test.
    pub(crate) const fn controls_everything(self) -> bool {
        match self {
            Self::ControlAnyTest | Self::DriveAgent => true,
            Self::ReadMetrics | Self::ReadTests | Self::PushSignal | Self::SubmitTest => false,
        }
    }
}

impl Kind {
    /// What such a client may do, wherever it is let in.
    pub const fn permissions(self) -> &'static [Permission] {
        use Permission::*;
        match self {
            // They answer, and never ask.
            Self::Agent | Self::Server => &[],
            // Not more: whoever uses a leader's API is a person or a program with a
            // certificate of its own.
            Self::Leader => &[DriveAgent],
            Self::Metrics => &[ReadMetrics],
            Self::Viewer => &[ReadMetrics, ReadTests],
            Self::Signal => &[PushSignal],
            Self::Submitter => &[ReadMetrics, ReadTests, SubmitTest],
            // Not `DriveAgent`: people use agents through a leader.
            Self::Operator => &[
                ReadMetrics,
                ReadTests,
                PushSignal,
                SubmitTest,
                ControlAnyTest,
            ],
        }
    }
}
