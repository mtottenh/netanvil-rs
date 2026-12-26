//! What a leader does with its queue and its agents, without a test that sends
//! anything and without waiting.
//!
//! The leader, its agents and the tests of the agents are tasks on the thread of
//! each test here, on a clock that only moves when the test waits, see
//! [`cluster`]. The agents are real ones whose tests are played by a runner that
//! follows a script, and the leader reaches them over connections in memory. So
//! the times and numbers that are asserted here are the only ones that can be.
//! The tests of a leader with agents that send requests are in
//! `queue_with_agents.rs`, which is another process: an agent takes the threads
//! of real tests into account wherever they come from.

#[path = "../../../netanvil-agent/tests/paused/agent.rs"]
mod agent;
mod cluster;
mod queue;
