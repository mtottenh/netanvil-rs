//! Shows a test that a leader runs which is another program.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use netanvil_distributed::{Answer, LeaderClient, LeaderError, TestId, TestInfo, TestStatus};
use netanvil_login::Leader;
use netanvil_proto::log::Log;
use netanvil_types::text::printable;

use crate::access;
use crate::commands::login;
use crate::dashboard::remote::{self, Elsewhere};
use crate::output::{self, Failure};

/// How often to ask the leader. It has something new about once a second.
const EVERY: Duration = Duration::from_secs(1);

/// `login` is the directory of the login at this leader, if it is not the usual one.
pub fn run(
    leader: &Leader,
    test: Option<String>,
    login: Option<PathBuf>,
    log: Arc<Log>,
) -> Result<ExitCode, Failure> {
    let client = check(leader, login).map_err(Failure::usage)?;
    // Nobody waits for a test that cannot be shown then.
    netanvil_dashboard::can_be_shown().map_err(|why| anyhow!("cannot show a test here: {why}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create tokio runtime")?;
    let last_words = runtime.block_on(async {
        let finder = Finder {
            client: &client,
            leader,
            test: test.map(TestId),
        };
        let first = finder.find().await?;
        let info = first.info.clone();
        let (view, teller) = remote::show_from_elsewhere(first, log)
            .map_err(|why| anyhow!("cannot show a test here: {why}"))?;
        let there = Elsewhere::new(client, info);
        teller.serve(&there, EVERY).await;
        drop(view);
        anyhow::Ok(there.last_words())
    })?;
    say(&last_words);
    Ok(ExitCode::SUCCESS)
}

/// What can be checked before the leader is contacted. It returns who will do that.
pub(crate) fn check(leader: &Leader, login: Option<PathBuf>) -> Result<LeaderClient> {
    access::refuse_tokens(&[access::API_TOKEN])?;
    login::client(leader, login)
}

/// Text of the leader can be in it.
fn say(text: &str) {
    let lines: Vec<_> = text.lines().map(printable).collect();
    output::note(format_args!("{}\n", lines.join("\n")));
}

/// Looks for the test that somebody wants to see.
struct Finder<'a> {
    client: &'a LeaderClient,
    leader: &'a Leader,
    /// Else the one that runs, or the next one.
    test: Option<TestId>,
}

impl Finder<'_> {
    /// Wait until there is a test with something to show. Returns everything about it
    /// that fits into one answer.
    async fn find(&self) -> Result<Answer> {
        let (mut said, mut is_there) = (String::new(), false);
        let mut known = None;
        loop {
            let waits_for = match self.look(&mut known).await {
                Ok(Found::Test(answer)) => return Ok(*answer),
                Ok(Found::Nothing(waits_for)) => waits_for,
                // It has answered before, so it may only have been started again.
                Err(e) if is_there && e.is::<LeaderError>() => format!("{e:#}, trying again"),
                Err(e) => return Err(e),
            };
            is_there = true;
            if said != waits_for {
                say(&waits_for);
                said = waits_for;
            }
            tokio::time::sleep(EVERY).await;
        }
    }

    /// `known` are the tests that were over before, once there was an answer.
    async fn look(&self, known: &mut Option<Vec<TestId>>) -> Result<Found> {
        let id = match &self.test {
            Some(id) => id.clone(),
            None => {
                let tests = self.tests().await?;
                let now = || over(&tests).map(|test| test.id.clone()).collect();
                let before = known.get_or_insert_with(now);
                if let Some(test) = next(&tests) {
                    test.id.clone()
                } else {
                    // The next one can fail before this hears of it.
                    for test in over(&tests).filter(|test| !before.contains(&test.id)) {
                        let answer = self.about(&test.id).await;
                        if let Some(answer) = answer.ok().filter(has_begun) {
                            return Ok(Found::Test(Box::new(answer)));
                        }
                    }
                    *before = now();
                    return Ok(Found::Nothing(self.no_test(&tests).await));
                }
            }
        };
        let answer = match self.about(&id).await {
            Ok(answer) => answer,
            Err(LeaderError::NotFound) => {
                let is_known = self.tests().await?.iter().any(|test| test.id == id);
                bail!(match is_known {
                    true => format!(
                        "the leader at {} is of an earlier release, which does not tell how its \
                         tests are",
                        self.leader
                    ),
                    false => format!(
                        "the leader at {} knows no test {id}; without --test, this shows the one \
                         that runs, or the next one",
                        self.leader
                    ),
                });
            }
            Err(e) => return Err(self.no_answer(e)),
        };
        if has_begun(&answer) {
            return Ok(Found::Test(Box::new(answer)));
        }
        if let Some(end) = remote::how_it_ended(&answer.info) {
            bail!(
                "{id}: {end}. The leader only tells how its latest test was. The result of this \
                 one, for whoever has logged in:\n{}",
                self.client.url(&id, "result")
            );
        }
        Ok(Found::Nothing(match answer.info.status {
            TestStatus::Queued => format!("{id}: waiting until its turn comes in the queue"),
            _ => format!("{id}: the test begins"),
        }))
    }

    async fn tests(&self) -> Result<Vec<TestInfo>> {
        self.client.tests().await.map_err(|e| self.no_answer(e))
    }

    async fn about(&self, id: &TestId) -> Result<Answer, LeaderError> {
        self.client.look(id, &remote::first_question()).await
    }

    fn no_answer(&self, error: LeaderError) -> anyhow::Error {
        anyhow::Error::new(error).context(format!("no answer from the leader at {}", self.leader))
    }

    /// What to say if there is no test to show.
    async fn no_test(&self, tests: &[TestInfo]) -> String {
        let mut text = format!("no test runs at {}, waiting for the next one", self.leader);
        if let Some(last) = over(tests).last() {
            if self.about(&last.id).await.is_ok_and(|it| has_begun(&it)) {
                text += &format!("; how the last one was: --test {}", last.id);
            }
        }
        text
    }
}

enum Found {
    Test(Box<Answer>),
    /// What this waits for.
    Nothing(String),
}

/// Whether there is something to show.
fn has_begun(answer: &Answer) -> bool {
    answer.news.about.is_some()
}

fn over(tests: &[TestInfo]) -> impl DoubleEndedIterator<Item = &TestInfo> {
    tests.iter().filter(|test| test.status.is_final())
}

/// The test that runs, or the next one, of those that a leader has.
fn next(tests: &[TestInfo]) -> Option<&TestInfo> {
    let waits = |test: &&TestInfo| test.status == TestStatus::Queued;
    let runs = |test: &&TestInfo| !waits(test) && !test.status.is_final();
    tests.iter().find(runs).or(tests.iter().find(waits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::remote::tests::test;

    #[test]
    fn the_test_that_runs_comes_before_the_next_one() {
        use TestStatus::{Cancelled, Completed, Failed, Queued, Running, Starting};
        let next_of = |all: &[TestStatus]| {
            let tests = all.iter().enumerate();
            let tests: Vec<_> = tests.map(|(i, s)| test(&i.to_string(), *s)).collect();
            next(&tests).map(|test| test.id.0.parse::<usize>().unwrap())
        };
        assert_eq!(next_of(&[]), None);
        assert_eq!(next_of(&[Completed, Failed, Cancelled]), None);
        assert_eq!(next_of(&[Completed, Queued, Queued]), Some(1));
        assert_eq!(next_of(&[Queued, Running, Queued]), Some(1));
        assert_eq!(next_of(&[Failed, Queued, Starting]), Some(2));
    }
}
