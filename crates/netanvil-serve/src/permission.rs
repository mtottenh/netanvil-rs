//! What clients may do.

use serde::Serialize;

use crate::Kind;

/// What a client needs for a route. Everything asks for permissions, and only the
/// table in [`Kind::permissions`] knows who has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Read metrics: how fast a test is and how it goes, but not what it does.
    ReadMetrics,
    /// See tests, their results, and the agents. What a test sends is only for
    /// those who may control it.
    ReadTests,
    /// Report the value of a signal by which the rate of a test is controlled.
    PushSignal,
    /// Submit tests without a plugin.
    SubmitTest,
    /// Submit tests with a plugin, which is a program that the agents run.
    SubmitPlugin,
    /// Change, stop and cancel the tests that one has submitted.
    ControlOwnTests,
    /// The same with those of others.
    ControlAnyTest,
    /// Use an agent.
    DriveAgent,
}

impl Permission {
    /// What it lets somebody do, for people: these words follow "can".
    pub const fn what_for(self) -> &'static str {
        match self {
            Self::ReadMetrics => "read metrics",
            Self::ReadTests => "see all tests and their results",
            Self::PushSignal => "send signals that change the rate of a test",
            Self::SubmitTest => "submit tests",
            Self::SubmitPlugin => "submit plugins that all agents then run",
            Self::ControlOwnTests => "change and stop own tests",
            Self::ControlAnyTest => "change and stop all tests and see everything in them",
            Self::DriveAgent => "control every agent",
        }
    }

    /// Whether it is only for looking at something.
    pub(crate) const fn only_reads(self) -> bool {
        match self {
            Self::ReadMetrics | Self::ReadTests => true,
            Self::PushSignal
            | Self::SubmitTest
            | Self::SubmitPlugin
            | Self::ControlOwnTests
            | Self::ControlAnyTest
            | Self::DriveAgent => false,
        }
    }

    /// Whether it lets somebody begin what goes on without him. Whoever has lost it a moment
    /// ago must not do that.
    pub(crate) const fn begins_something(self) -> bool {
        match self {
            Self::SubmitTest | Self::SubmitPlugin => true,
            Self::ReadMetrics
            | Self::ReadTests
            | Self::PushSignal
            | Self::ControlOwnTests
            | Self::ControlAnyTest
            // An agent ends a test when it hears that its leader is not one any more.
            | Self::DriveAgent => false,
        }
    }

    /// Whether it is for everything that happens at a service. Whoever has it must
    /// always be able to stop a test.
    pub(crate) const fn controls_everything(self) -> bool {
        match self {
            Self::ControlAnyTest | Self::DriveAgent => true,
            Self::ReadMetrics
            | Self::ReadTests
            | Self::PushSignal
            | Self::SubmitTest
            | Self::SubmitPlugin
            | Self::ControlOwnTests => false,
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
            // Not plugins: the secrets of a CI job leak most easily.
            Self::Submitter => &[ReadMetrics, ReadTests, SubmitTest, ControlOwnTests],
            // Not `DriveAgent`: behind the back of a leader nothing would be recorded.
            Self::Operator => &[
                ReadMetrics,
                ReadTests,
                PushSignal,
                SubmitTest,
                SubmitPlugin,
                ControlOwnTests,
                ControlAnyTest,
            ],
        }
    }
}
