//! What the tests on a paused clock rely on about the order of things at one
//! instant, here and in the tests of a leader with such agents.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use crate::agent::World;

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// Whoever waits for something is told the instant at which it happened, and
/// goes on before anything else of the next step.
#[test]
fn a_wait_ends_at_the_instant_of_what_it_waits_for() {
    let world = World::start();
    let done = Rc::new(Cell::new(0));
    let task = done.clone();
    world.spawn(async move {
        for step in 1..=3 {
            tokio::time::sleep(ms(5)).await;
            task.set(step);
        }
    });
    assert_eq!(world.until(|| done.get() == 1), ms(5));
    assert_eq!((world.elapsed(), done.get()), (ms(6), 1));
    // What is due at the step of the look is not seen by it.
    world.sleep(ms(3));
    assert_eq!(world.until(|| done.get() == 2), ms(10));
    assert_eq!(world.until(|| done.get() == 3), ms(15));
    // What holds already is found at once.
    assert_eq!(world.until(|| done.get() == 3), ms(16));
    assert_eq!(world.elapsed(), ms(17));
}

/// Time that a test lets pass ends after everything that is due by then.
#[test]
fn time_passes_with_everything_that_is_due_in_it() {
    let world = World::start();
    let done = Rc::new(Cell::new(false));
    let task = done.clone();
    world.spawn(async move {
        tokio::time::sleep(ms(5)).await;
        // Whatever follows without a wait belongs to the same instant.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        task.set(true);
    });
    world.sleep(ms(4));
    assert!(!done.get());
    world.sleep(ms(1));
    assert!(done.get());
    assert_eq!(world.elapsed(), ms(5));
}

/// An agent that has started a test has set its timers before the leader that
/// hears of the start sets its own. So what is due at an agent at the instant at
/// which its leader looks has happened.
#[test]
fn of_two_things_that_are_due_at_one_instant_the_one_that_was_set_first_comes_first() {
    let world = World::start();
    let order = Rc::new(RefCell::new(Vec::new()));
    let wait = |name: &'static str, set_at: u64, due_at: u64| {
        let order = order.clone();
        world.spawn(async move {
            tokio::time::sleep(ms(set_at)).await;
            tokio::time::sleep(ms(due_at - set_at)).await;
            order.borrow_mut().push((name, set_at));
        });
    };
    // From far away and from close by, and in each order of the tasks.
    wait("a", 0, 70_000);
    wait("b", 100, 70_000);
    wait("c", 69_990, 70_000);
    wait("d", 5000, 70_000);
    wait("e", 3, 70_000);
    world.sleep(ms(70_000));
    let order = order.take();
    assert_eq!(
        order,
        [("a", 0), ("e", 3), ("b", 100), ("d", 5000), ("c", 69_990)]
    );

    // A timer that goes off again and again is set again when it goes off.
    let order = Rc::new(RefCell::new(Vec::new()));
    let every_second = |name: &'static str| {
        let order = order.clone();
        world.spawn(async move {
            let mut ticker = tokio::time::interval(ms(1000));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                order.borrow_mut().push(name);
            }
        });
    };
    let sleeps = order.clone();
    world.spawn(async move {
        loop {
            tokio::time::sleep(ms(1000)).await;
            sleeps.borrow_mut().push("sleep");
        }
    });
    every_second("ticker");
    world.sleep(ms(3000));
    assert_eq!(order.take(), ["sleep", "ticker"].repeat(3));
}
