//! What an agent does with its tests, their leaders and those who control it
//! by hand, without a test that sends anything and without waiting.
//!
//! The tests of the agent are played by a runner that follows a script, on the
//! thread of each test and on a clock that only moves when the test waits, see
//! [`agent`]. So the times and numbers that are asserted here are the only ones
//! that can be. The tests that need a real test on real threads are in the
//! other files, which are other processes: a test here must not share its
//! process with threads of real tests, which an agent takes into account
//! wherever they come from.

mod agent;
mod leader_commands;
mod runs_like_the_cli;
mod several_leaders;
mod unruly_tests;
mod world;
