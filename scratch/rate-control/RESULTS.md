# Results of the experiments on the rate control

Made by `ablations.py` on main at 3ac92acd plus the decision recorder. Each change was applied alone;
then the seven suites ran (`golden.sh`) and every decision was compared with the recording of main
(`compare_golden.py`): 2,419 controllers and 791,798 decisions from 147 tests. 1,413 of the controllers
belong to scenario tests, 1,006 to `any_valid_config`, which feeds random metrics and commands to random
configurations.

"In scenarios" and "random" count controllers with a difference at any tick; "state only" are those of them
whose rates are the same; "missing" are controllers of tests that stopped at a failed assertion.

## Rules of the arbiter

| Change | Failing tests | Differ in scenarios | Differ, random | State only | Missing | Largest change of a mean rate | Tests that fail |
|---|---|---|---|---|---|---|---|
| `arb-no-escalation` | 4 | 64 | 368 | 265 | 3 | 128.13% | a_jump_that_smoothing_hides_at_first_is_answered_with_a_hard_cut_soon, after_a_severe_first_cut_it_can_still_get_much_worse, one_cut_ahead_of_the_feedback_if_it_gets_much_worse, the_same_event_does_not_lead_to_a_third_cut |
| `arb-no-escalated-flag` | 3 | 68 | 269 | 209 | 0 | 85.81% | a_queue_from_before_a_command_may_get_slower_until_it_is_gone, the_same_event_does_not_lead_to_a_third_cut, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-no-recovering` | 4 | 51 | 306 | 218 | 0 | 54.85% | a_limit_is_kept_when_metrics_arrive_late, a_queue_from_before_a_command_may_get_slower_until_it_is_gone, a_recovering_constraint_does_not_hold_back_another, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-no-peak-clause` | 3 | 44 | 269 | 195 | 0 | 54.85% | a_limit_is_kept_when_metrics_arrive_late, a_queue_from_before_a_command_may_get_slower_until_it_is_gone, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-no-smoothing-remembers` | 2 | 15 | 220 | 157 | 0 | 84.92% | a_queue_from_before_a_command_may_get_slower_until_it_is_gone, there_is_no_other_cut_when_only_the_smoothing_remembers_the_trouble |
| `arb-no-wait-at-all` | 26 | 264 | 704 | 464 | 306 | 87.62% | a_cut_before_a_hold_has_no_consequences_after_it, a_floor_that_does_not_hold_is_given_up_for_good, a_hard_cut_is_for_all_of_the_trouble_even_if_smoothing_hides_a_part, a_jump_that_smoothing_hides_at_first_is_answered_with_a_hard_cut_soon, a_limit_is_kept_when_metrics_arrive_late, a_metric_that_was_bad_at_the_last_cut_did_not_get_worse_since, a_queue_from_before_a_command_may_get_slower_until_it_is_gone, a_rate_lowered_by_command_is_not_judged_by_the_requests_before, a_recovering_constraint_does_not_hold_back_another, a_second_short_hold_does_not_hide_the_rate_before_the_first, a_short_outage_at_any_time_does_not_stop_the_tuning, a_slight_violation_at_the_command_does_not_hide_a_collapse, a_target_that_collapses_during_a_command_gets_a_cut, a_wait_that_is_over_does_not_begin_again_when_the_target_collapses, after_a_severe_first_cut_it_can_still_get_much_worse, an_overload_that_goes_on_after_a_command_is_cut_as_soon_as_after_a_cut, commands_that_hardly_change_the_rate_do_not_put_off_a_cut, failures_at_the_lowest_rate_are_forgotten_when_the_target_is_back, few_answers_behind_a_long_latency_are_no_reason_for_a_cut, growth_ends_as_soon_as_the_limit_is_exceeded, half_of_the_capacity_is_found_again, one_cut_ahead_of_the_feedback_if_it_gets_much_worse, one_cut_per_feedback_delay_on_a_lagging_signal, one_event_that_shows_in_several_metrics_leads_to_one_cut, switching_to_another_constraint_is_smooth, the_same_event_does_not_lead_to_a_third_cut |
| `arb-level-without-momentary` | 2 | 47 | 306 | 232 | 0 | 67.41% | a_hard_cut_is_for_all_of_the_trouble_even_if_smoothing_hides_a_part, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-no-descent` | 6 | 68 | 486 | 181 | 4 | 173.69% | a_jump_that_smoothing_hides_at_first_is_answered_with_a_hard_cut_soon, a_lost_signal_follows_on_missing, a_lower_maximum_does_not_end_a_cut_that_leads_further_down, long_control_intervals_do_not_leap_over_the_limit, pid_increases_obey_cooldown_and_growth_limits, timeouts_during_warmup_cut_the_rate |
| `arb-delay-without-latency` | 4 | 787 | 583 | 882 | 26 | 79.31% | a_queue_from_before_a_command_may_get_slower_until_it_is_gone, a_short_outage_at_any_time_does_not_stop_the_tuning, autotuned_loop_settles_over_gains_lags_and_delays, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-no-learned-cooldown` | 1 | 91 | 318 | 337 | 2 | 14.55% | cooldown_follows_the_time_that_recovery_took |
| `arb-no-floor-discard` | 3 | 13 | 5 | 3 | 0 | 69.25% | a_floor_that_does_not_hold_is_given_up_for_good, control_actions_are_validated_and_take_effect, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-no-record-healthy` | 5 | 36 | 36 | 17 | 26 | 73.52% | a_minimum_of_zero_is_not_a_trap, a_short_outage_at_any_time_does_not_stop_the_tuning, an_outage_during_the_tuning_is_not_the_delay_of_the_target, autotuning_ends_on_queues_at_any_operating_point, half_of_the_capacity_is_found_again |
| `arb-failure-rate-without-culprit` | 4 | 331 | 198 | 402 | 13 | 43.29% | a_limit_is_kept_when_metrics_arrive_late, autotuning_ends_on_queues_at_any_operating_point, the_rate_that_caused_a_failure_is_remembered, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-failure-on-every-cut` | 0 | 31 | 241 | 234 | 0 | 18.19% |  |
| `arb-no-min-completed` | 2 | 29 | 240 | 8 | 2 | 1977.95% | a_window_with_few_of_the_requests_that_were_due_does_not_allow_growth, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `arb-no-stall-cut` | 3 | 18 | 167 | 91 | 2 | 266.10% | a_hung_target_is_not_healthy, a_slow_target_is_given_until_the_request_timeout, a_target_that_stops_answering_is_noticed_without_in_flight_counts |
| `arb-no-first-answer-patience` | 1 | 2 | 1 | 0 | 2 | 42.09% | a_slow_target_is_given_until_the_request_timeout |
| `arb-no-wait-for-command` | 9 | 227 | 7 | 21 | 269 | 67.50% | a_queue_from_before_a_command_may_get_slower_until_it_is_gone, a_rate_lowered_by_command_is_not_judged_by_the_requests_before, a_second_short_hold_does_not_hide_the_rate_before_the_first, a_slight_violation_at_the_command_does_not_hide_a_collapse, a_target_that_collapses_during_a_command_gets_a_cut, a_wait_that_is_over_does_not_begin_again_when_the_target_collapses, an_overload_that_goes_on_after_a_command_is_cut_as_soon_as_after_a_cut, commands_that_hardly_change_the_rate_do_not_put_off_a_cut, few_answers_behind_a_long_latency_are_no_reason_for_a_cut |
| `arb-no-see-command` | 0 | 46 | 1 | 1 | 0 | 47.93% |  |
| `arb-no-stop-waiting` | 4 | 16 | 2 | 0 | 188 | 33.79% | a_collapse_between_two_commands_is_not_hidden_by_the_second, a_collapse_is_noticed_if_new_requests_are_dropped_or_rejected, a_slight_violation_at_the_command_does_not_hide_a_collapse, a_target_that_collapses_during_a_command_gets_a_cut |
| `arb-no-disregard` | 2 | 158 | 6 | 45 | 65 | 19.48% | a_rate_lowered_by_command_is_not_judged_by_the_requests_before, a_target_that_collapses_during_a_command_gets_a_cut |
| `arb-no-track-awaits` | 4 | 40 | 1 | 0 | 157 | 46.57% | a_rate_lowered_by_command_is_not_judged_by_the_requests_before, a_slight_violation_at_the_command_does_not_hide_a_collapse, a_target_that_collapses_during_a_command_gets_a_cut, an_overload_that_goes_on_after_a_command_is_cut_as_soon_as_after_a_cut |

## Rules of the threshold

| Change | Failing tests | Differ in scenarios | Differ, random | State only | Missing | Largest change of a mean rate | Tests that fail |
|---|---|---|---|---|---|---|---|
| `thr-no-sudden` | 6 | 88 | 238 | 270 | 344 | 105.36% | a_target_that_collapses_after_a_command_gets_a_cut, a_target_that_collapses_during_a_command_gets_a_cut, a_very_bad_window_counts_at_once_only_after_another_bad_one, a_wait_that_is_over_does_not_begin_again_when_the_target_collapses, growth_ends_as_soon_as_the_limit_is_exceeded, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `thr-no-foreign-patience` | 2 | 17 | 15 | 9 | 3 | 17.86% | mild_violation_is_not_tolerated_forever, persistence_and_self_caused_cap_delay_a_cut |
| `thr-no-extreme-shortcut` | 1 | 1 | 155 | 95 | 4 | 10.06% | persistence_and_self_caused_cap_delay_a_cut |
| `thr-no-slow-band` | 1 | 135 | 60 | 68 | 0 | 293.56% | timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `thr-bands-without-momentary` | 1 | 265 | 108 | 231 | 20 | 166.15% | growth_ends_as_soon_as_the_limit_is_exceeded |
| `thr-no-forget-failures-on-cut` | 4 | 58 | 95 | 38 | 5 | 65.91% | a_failure_rate_just_below_the_limit_is_mostly_tolerated, failures_before_a_cut_do_not_cause_another, random_timeouts_do_not_keep_the_rate_down_after_an_outage, timeouts_that_are_over_do_not_change_how_the_tuning_ends |

## Rules of the setpoint

| Change | Failing tests | Differ in scenarios | Differ, random | State only | Missing | Largest change of a mean rate | Tests that fail |
|---|---|---|---|---|---|---|---|
| `set-no-reset-feedback` | 3 | 212 | 311 | 182 | 17 | 124.29% | a_noisy_loop_that_is_not_selected_leaves_the_rate_alone, noise_does_not_ratchet_an_overridden_loop, timeouts_in_short_pauses_do_not_add_up |
| `set-no-wait-for-news` | 2 | 23 | 80 | 52 | 1 | 38.22% | the_rate_is_held_after_requests_without_an_answer, the_rate_is_held_until_all_kinds_of_failures_are_over |
| `set-no-smooth-certain` | 1 | 81 | 101 | 57 | 2 | 12247.36% | a_target_that_loses_every_third_window_gets_less_load |
| `set-no-returning` | 1 | 240 | 3 | 1 | 12 | 25.03% | autotuned_loop_settles_over_gains_lags_and_delays |
| `set-no-too-high` | 1 | 28 | 0 | 0 | 0 | 10.12% | timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `set-no-flat-until` | 0 | 9 | 0 | 0 | 0 | 32.98% |  |
| `set-no-saturation-caution` | 1 | 10 | 0 | 0 | 1 | 19.92% | autotuning_ends_if_the_metric_shows_nothing_until_the_target_is_near |
| `set-no-max-overshoots` | 2 | 2 | 1 | 0 | 5 | 12.61% | autotuning_ends_although_the_target_refuses_requests_again_and_again, timeouts_in_short_pauses_do_not_add_up |
| `set-no-learned-delay` | 4 | 64 | 8 | 2 | 30 | 43.04% | an_outage_during_the_tuning_is_not_the_delay_of_the_target, autotuning_copes_with_dead_times_of_many_intervals, autotuning_ends_on_queues_at_any_operating_point, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `set-no-far-beyond` | 0 | 31 | 134 | 90 | 0 | 73.37% |  |
| `set-no-growth-in-gaps` | 1 | 2 | 95 | 78 | 0 | 48.46% | a_signal_every_18_seconds_is_enough |
| `set-cautious-gains-at-once` | 17 | 232 | 388 | 163 | 86 | 1411.55% | a_capacity_change_is_followed_in_minutes_despite_strong_noise, a_settled_queue_is_not_far_from_the_target, a_short_outage_at_any_time_does_not_stop_the_tuning, a_step_test_starts_over_after_the_signal_was_lost, a_step_test_starts_over_for_a_new_target, a_test_that_ends_far_from_the_target_says_so, an_outage_during_the_tuning_is_not_the_delay_of_the_target, autotuned_loop_settles_over_gains_lags_and_delays, autotuning_copes_with_dead_times_of_many_intervals, autotuning_ends_on_queues_at_any_operating_point, cuts_after_an_overshoot_become_rarer, failures_at_the_lowest_rate_are_forgotten_when_the_target_is_back, idle_time_can_be_a_setpoint_if_it_is_known_to_fall, measured_gains_never_rise_with_the_target_and_given_ones_stay, only_automatic_gains_need_tuning, only_what_is_known_about_the_end_is_said_about_a_setpoint, release_during_exploration_keeps_the_held_rate |
| `set-approach-without-step-test` | 9 | 245 | 29 | 16 | 35 | 164.32% | a_capacity_change_is_followed_in_minutes_despite_strong_noise, a_step_test_starts_over_after_the_signal_was_lost, a_step_test_starts_over_for_a_new_target, a_test_that_ends_far_from_the_target_says_so, autotuned_loop_settles_over_gains_lags_and_delays, autotuning_copes_with_dead_times_of_many_intervals, measured_gains_never_rise_with_the_target_and_given_ones_stay, release_during_exploration_keeps_the_held_rate, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `set-gains-end-the-overshoot` | 0 | 0 | 2 | 2 | 0 | 0.00% |  |

## Rules of the metrics

| Change | Failing tests | Differ in scenarios | Differ, random | State only | Missing | Largest change of a mean rate | Tests that fail |
|---|---|---|---|---|---|---|---|
| `met-no-evidence` | 3 | 21 | 280 | 145 | 12 | 1267.76% | a_failure_rate_just_below_the_limit_is_mostly_tolerated, failures_before_a_hold_do_not_count_after_it, random_timeouts_do_not_keep_the_rate_down_after_an_outage |
| `met-no-majority` | 6 | 4 | 453 | 304 | 29 | 339.39% | a_target_that_stops_answering_does_not_look_fast, an_unlucky_window_is_not_an_outage, autotuning_ends_although_the_target_refuses_requests_again_and_again, controller::metric::tests::a_criterion_and_a_controller_see_the_same_latency, controller::metric::tests::failures_before_a_cut_are_forgotten, controller::metric::tests::failures_do_not_improve_the_latency |
| `met-no-tail` | 11 | 68 | 545 | 293 | 28 | 36251.40% | a_few_percent_of_timeouts_all_the_time_keep_the_rate_low, a_target_that_loses_every_third_window_gets_less_load, a_target_that_stops_answering_does_not_look_fast, controller::metric::tests::a_criterion_and_a_controller_see_the_same_latency, controller::metric::tests::requests_that_were_not_issued_say_nothing_about_the_latency, latency_counts_as_unbounded_when_the_tail_times_out, lost_requests_that_give_up_their_sockets_keep_the_load_near_the_capacity, the_rate_is_held_after_requests_without_an_answer, the_rate_is_held_until_all_kinds_of_failures_are_over, timeouts_in_short_pauses_do_not_add_up, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `met-never-over` | 3 | 22 | 132 | 89 | 33 | 52.02% | a_setpoint_follows_an_outage_down_and_its_end_up, the_rate_is_held_after_requests_without_an_answer, timeouts_in_short_pauses_do_not_add_up |

## Constants

| Change | Failing tests | Differ in scenarios | Differ, random | State only | Missing | Largest change of a mean rate | Tests that fail |
|---|---|---|---|---|---|---|---|
| `const-RECOVERING-0.6` | 3 | 28 | 78 | 54 | 0 | 36.49% | a_queue_from_before_a_command_may_get_slower_until_it_is_gone, a_recovering_constraint_does_not_hold_back_another, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-RECOVERING-0.9` | 1 | 13 | 44 | 38 | 0 | 18.54% | timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-ESCALATING-1.5` | 2 | 12 | 30 | 28 | 1 | 80.75% | after_a_severe_first_cut_it_can_still_get_much_worse, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-ESCALATING-3` | 2 | 10 | 29 | 23 | 1 | 85.52% | one_cut_ahead_of_the_feedback_if_it_gets_much_worse, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-MIN_COMPLETED-0.25` | 1 | 21 | 29 | 0 | 1 | 98.03% | a_window_with_few_of_the_requests_that_were_due_does_not_allow_growth |
| `const-MIN_COMPLETED-0.75` | 3 | 27 | 13 | 0 | 0 | 137.55% | a_minimum_of_zero_is_not_a_trap, a_window_with_few_of_the_requests_that_were_due_does_not_allow_growth, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-STALL_CUT-0.75` | 0 | 19 | 54 | 2 | 0 | 31.94% |  |
| `const-CLEARLY_HIGHER-1.2` | 0 | 0 | 0 | 0 | 0 |  |  |
| `const-EXTREME-2` | 0 | 56 | 60 | 57 | 0 | 67.44% |  |
| `const-EXTREME-4` | 1 | 38 | 55 | 45 | 0 | 94.71% | a_hard_cut_is_for_all_of_the_trouble_even_if_smoothing_hides_a_part |
| `const-HOLD_FROM-0.9` | 2 | 116 | 10 | 0 | 5 | 33.38% | a_signal_every_18_seconds_is_enough, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-SLOW_FROM-0.5` | 2 | 181 | 67 | 93 | 2 | 73.78% | a_failure_rate_just_below_the_limit_is_mostly_tolerated, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-APPROACH_PACE-0.3` | 1 | 288 | 35 | 0 | 6 | 135.92% | autotuning_ends_on_queues_at_any_operating_point |
| `const-APPROACH_PACE-0.5` | 2 | 255 | 31 | 0 | 11 | 130.34% | autotuning_copes_with_dead_times_of_many_intervals, autotuning_ends_on_queues_at_any_operating_point |
| `const-TEST_FROM-0.6` | 1 | 256 | 3 | 0 | 0 | 92.59% | timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-TEST_UP_TO-1.3` | 3 | 98 | 3 | 2 | 22 | 43.14% | a_test_that_ends_far_from_the_target_says_so, autotuning_copes_with_dead_times_of_many_intervals, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-BELOW_CROSSING-0.9` | 1 | 71 | 26 | 1 | 6 | 27.11% | autotuning_ends_on_queues_at_any_operating_point |
| `const-MAX_ELASTICITY-4` | 1 | 19 | 1 | 0 | 0 | 19.17% | timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-FALLEN-0.8` | 2 | 35 | 0 | 0 | 16 | 81.78% | autotuned_loop_settles_over_gains_lags_and_delays, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-SETTLING-1.2` | 2 | 64 | 3 | 2 | 24 | 16.68% | autotuned_loop_settles_over_gains_lags_and_delays, autotuning_ends_on_queues_at_any_operating_point |
| `const-STEEP_GAIN-20` | 0 | 64 | 30 | 10 | 0 | 15.68% |  |
| `const-STEEP_GAIN-45` | 4 | 69 | 30 | 10 | 12 | 29.60% | a_short_outage_at_any_time_does_not_stop_the_tuning, an_outage_during_the_tuning_is_not_the_delay_of_the_target, autotuning_ends_on_queues_at_any_operating_point, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-LATE_GAIN-7.5` | 3 | 26 | 1 | 1 | 0 | 11.53% | a_capacity_change_is_followed_in_minutes_despite_strong_noise, a_target_that_did_not_respond_in_time_is_assumed_to_be_slow, timeouts_that_are_over_do_not_change_how_the_tuning_ends |
| `const-KEEPING_UP-0.7` | 0 | 0 | 0 | 0 | 0 |  |  |

## Order of steps in tick

| Change | Failing tests | Differ in scenarios | Differ, random | State only | Missing | Largest change of a mean rate | Tests that fail |
|---|---|---|---|---|---|---|---|
| `ord-latency-before-shortfall` | 0 | 0 | 0 | 0 | 0 |  |  |
| `ord-level-after-see-command` | 0 | 0 | 0 | 0 | 0 |  |  |
| `ord-compose-in-reverse` | 0 | 58 | 223 | 281 | 0 | 0.00% |  |
| `ord-stop-waiting-after-disregard` | 0 | 86 | 2 | 88 | 0 | 0.00% |  |
| `ord-episode-end-after-compose` | 0 | 0 | 0 | 0 | 0 |  |  |

## Lifetime of state (fault B)

| Change | Failing tests | Differ in scenarios | Differ, random | State only | Missing | Largest change of a mean rate | Tests that fail |
|---|---|---|---|---|---|---|---|
| `life-forget-peak-with-episode` | 0 | 2 | 165 | 113 | 0 | 52.02% |  |
| `life-episode-scoped` | 0 | 2 | 268 | 190 | 0 | 21.54% |  |
| `life-backoff-none-with-episode` | 0 | 29 | 559 | 383 | 0 | 79.00% |  |
| `life-cut-severity-only-in-episode` | 0 | 0 | 16 | 12 | 0 | nan |  |

### The fix of B in three forms, after the second opposing review

The reset where an episode ends in `tick`, on main at 3ac92acd. Tests: the outage
(`an_outage_that_is_over_does_not_delay_the_first_cut_of_the_next_violation`, first review) and the floor
(`a_floor_that_held_is_not_given_up_for_one_bad_window_18_s_later` and `..._five_minutes_later`, second
review). The seven suites pass in every row; the three tests are extra.

| Form | Outage test | Two floor tests | Differ from main: scenarios | random | State only |
|---|---|---|---|---|---|
| main | fails: first cut after 33 s, not 3 s | fail: (720, floor 576), not (800, 760) and (800, 800) | | | |
| `peak` (three lines, `review/fault-b-in-place-with-tests.patch`) | passes | fail, as on main | 2 | 165 | 113 |
| `peak` and `floored` (four lines, `review/fault-b-and-floor-with-tests.patch`) | passes | pass | 2 | 166 | 113 |
| One function of `Backoff`: `peak`, `worse`, `floored`, and `escalated` after a cut (`review/fault-b-as-one-function-with-tests.patch`) | passes | pass | 2 | 268 | 190 |

Between the forms: `floored` changes 2 controllers, both with random input (1 in state only). `worse` and
`escalated` change 113 more, all with random input (87 in state only). So a stale `worse` or `escalated`
does change decisions, but I have no scenario that shows whether it does harm. The one function equals
`life-episode-scoped` above. Its pattern names every field of `Backoff` without `..`, so a new field does
not compile until the function says whether it ends with the violation.

The floor tests need the rate to be at the floor still. With the default window of the floor (60 s) that
is about half a minute after the episode; the test with five minutes sets `floor.window` to 900 s and
keeps the load just below the limit.

## Scenarios (`crates/netanvil-core/tests/scratch_rate_control.rs`)

All on a simulated queue with a pool of about 1,000 requests per second, control
interval 3 s, unless noted.

| What | Test | Result on main |
|---|---|---|
| The prototype decides as main does | `golden.sh`, `compare_golden.py` | 2,419 of 2,419 controllers identical at every tick; 791,798 decisions; 147 tests |
| Two recordings of main | the same | identical; also a debug build against one with `opt-level = 2` |
| Fault A: seconds until 90% of the old rate after one hang of 5 s | `fault_a_recovery_after_a_hang` | threshold 28 to 97; setpoint with manual gains 109 to 154; autotuned setpoint 79 to 178 |
| Fault B: first cut of a violation after an earlier, unrelated outage | `fault_b_first_cut_of_a_later_violation` | 3.0 s without the earlier outage, 6.0 s with it |
| Fault B as a unit test | `reaction.rs`: `the_peak_of_an_episode_that_is_over_delays_the_next_first_cut` | passes with today's lifetimes |
| A setpoint that gets gains by command during an overshoot | `setpoint.rs`: `set_gains_during_an_overshoot_leaves_a_violation_that_never_ends` | still violated after 200 windows at half the target |
| The same in a closed loop | `unintended_gains_during_an_overshoot` | believed failure rate after a later cut at 490: 991 (command in the window of the cut) against 485 (three windows later) |

### A hang of 5 s again and again: mean rate after 900 s, three seeds

| Constraint | Every | main | `peak` forgotten with the episode | all of the episode forgotten |
|---|---|---|---|---|
| threshold p99 < 100 ms | 60 s | 416, 375, 270 | 411, 270, 424 | 411, 270, 424 |
| | 120 s | 760, 760, 776 | 760, 760, 776 | 760, 760, 776 |
| | 300 s | 849, 870, 873 | 849, 870, 873 | 849, 870, 873 |
| setpoint p99 = 100 ms, kp 0.05, ki 0.005 | 60 s | 653, 654, 654 | 653, 654, 654 | 653, 654, 654 |
| | 120 s | 744, 747, 745 | 664, 670, 669 | 664, 670, 669 |
| | 300 s | 850, 879, 831 | 833, 826, 831 | 833, 826, 831 |
| setpoint p99 = 100 ms, kp 0.1, ki 0.05 | 60 s | 414, 425, 401 | 414, 425, 401 | 414, 425, 401 |
| | 120 s | 564, 538, 562 | 564, 540, 540 | 564, 540, 540 |
| | 300 s | 634, 776, 634 | 620, 693, 634 | 620, 693, 634 |
| setpoint p99 = 100 ms, autotuned | 60 s | 658, 659, 659 | 658, 659, 659 | 658, 659, 659 |
| | 120 s | 727, 668, 658 | 662, 679, 663 | 662, 679, 663 |
| | 300 s | 825, 805, 808 | 825, 805, 808 | 825, 805, 808 |

### A violation that comes and goes: cuts within one feedback delay of 30 s

`fault_b_cuts_of_a_violation_that_comes_and_goes`. One cut is what the rule of one
cut per feedback delay allows.

| Limit exceeded in | main | `peak` forgotten | all of the episode forgotten | `Backoff` dropped with the episode |
|---|---|---|---|---|
| 1 of every 2 windows | 1 | 1 | 1 | 4 |
| 2 of every 3 windows | 1 | 1 | 1 | 3 |
| 3 of every 4 windows | 1 | 1 | 1 | 2 |
| 1 of every 3 windows | 1 | 1 | 1 | 3 |

## The 43 commits by cause

`git log --no-merges 4909779..origin/main -- crates/netanvil-core/src/controller`
(the clone has to be complete; a shallow one shows 34). Causes: (a) wrong
mathematics, (b) wrong or missing input, (c) state in the wrong place or kept too
long, (d) interaction of two rules, (e) missing case, (f) only tests or words,
(g) another feature or the interface. "Follows" names the commit whose work it
revises.

| Commit | Dec | Cause | What | Follows |
|---|---|---|---|---|
| 05d69871 | 22 16:02 | rebuild | Constraints return requests, the arbiter owns the rate; PID on ln(rate); step test and SIMC gains; one cut per feedback delay | |
| 58d877c1 | 22 17:39 | rebuild | Longer observation of step responses; fractions judged by their sample; each constraint waits on its own (`peak` per constraint) | 05d69871 |
| e3f2ab09 | 22 17:42 | f | Test: any valid configuration survives any metrics | |
| ca8a5d38 | 22 17:51 | f | Tests of the policies one by one | |
| 104a03c5 | 22 18:11 | f | Tests | |
| 736bb1e6 | 22 19:51 | g | Generator errors are counted | |
| 98b14335 | 22 20:22 | a, b | Noise was taken for dead time, gains 20 times too low; fractions near the limit need more requests | 58d877c1 |
| 3e82552d | 23 02:39 | b | Failed requests had the latency of their failure | |
| 12f821cc | 23 04:33 | b | Which failures say that the latency is long | 3e82552d |
| c234a19f | 23 06:21 | g | A stopped test does not pass | |
| 92a4aa4a | 23 09:11 | b | A target that refuses most requests is overloaded | 12f821cc |
| 1638eb80 | 23 14:11 | b | ... but not after one unlucky window | 92a4aa4a |
| 8e88fa0a | 23 16:14 | e | A schedule changes the rate at the time of each step | |
| eb884d0f | 23 18:53 | g | Limits of zero are refused | |
| 1c5f48db | 23 19:22 | a, b, d, e | Step test on queues; lost and rare signals; one event in several metrics leads to one cut (`level`, `worse`); an outage is not the delay of the metric | 58d877c1 |
| aa4b2c4e | 23 19:45 | a, b, c | An overshoot that nothing ended; cautious gains lowered twice; rare signals smoothed over minutes | 1c5f48db |
| 7d19cc70 | 23 20:58 | g | Two rules of the autotuning dropped that made no difference | 1c5f48db |
| 4344cd85 | 23 22:06 | f | | |
| 3a4eb070 | 23 22:26 | d, b | Smoothing hid how bad it was at the cut (`level`); no growth on few answers | 1c5f48db |
| 777e22fb | 23 22:38 | f | | |
| d3497c5b | 24 01:20 | e, b | A signal lost while beyond its limit kept the rate too high; noise looked like a wrong direction; note "not reached" | |
| b652f066 | 24 01:57 | a | The direction was compared with values at high rates | d3497c5b |
| 07ffdc50 | 24 05:10 | b | The note "not reached" only without doubt | d3497c5b |
| bb4a3300 | 24 05:54 | f | Text of a warning | |
| e9b7a4ad | 24 11:39 | f | Constants made public for the help | |
| 0fdbc903 | 24 14:17 | f | Documents compared with the program | |
| f504b211 | 24 15:19 | e | Commands take effect at once | 8e88fa0a |
| 20668936 | 24 17:04 | d | After a command the old requests were taken for an overload (`commanded`, `held`, `disregard`) | f504b211 |
| 1858ff98 | 24 17:07 | c | The time of the next step came from a clock that stands still during setup | 8e88fa0a |
| edb4fcad | 24 19:18 | g | The gains are named with their units | |
| 8fd36157 | 24 19:21 | c, e | The wait after a command began again when the latency rose (`waiting_until`, `level: Option`); a hold before the start | 20668936 |
| 9b6e5f6c | 24 19:31 | d | A queue from before a command may get slower (`escalated` gets a second meaning) | 8fd36157 |
| 8cad6037 | 24 20:51 | d | A target that collapses during that wait (`shortfall.rs`) | 9b6e5f6c |
| 7f336836 | 24 21:15 | a | Overflow in the count of answers | 8cad6037 |
| ead11c90 | 24 21:58 | g | The trace file is emptied when the test starts | |
| e5c4b82e | 24 22:31 | b | Only successful requests are progress | 8cad6037 |
| 0ebf839a | 24 23:52 | b | Unanswered requests count in the percentiles | 1638eb80 |
| dbb027c3 | 25 01:32 | b | ... but drops at the in-flight limit are not an infinite latency | 0ebf839a |
| 250da2f1 | 25 02:02 | b, c | A setpoint took the largest error again in every window | 0ebf839a |
| be6d10bf | 25 05:31 | d, a | The median hid windows without answers; the derivative after a hold | 250da2f1 |
| 4494560e | 25 07:59 | c, f | The seconds of a hold belong to the last error; tests | be6d10bf |
| a8952886 | 25 12:06 | g | One format of results | |
| adaba84a | 25 16:21 | g | Who may see error messages | |

Counted as fixes: (a) 6, (b) 14, (c) 5, (d) 6, (e) 5, which is 36 in 25 commits.
22 of the 25 follow another commit of the list, and 19 of them one that was less
than a day old (not 1c5f48db, 1858ff98 and 0ebf839a). Three follow none: 3e82552d,
8e88fa0a, d3497c5b. Two chains hold 16:
nine commits on what a failed request says about the latency (3e82552d to
4494560e, 53 hours), and seven on the wait after a command (f504b211 to e5c4b82e,
7 hours).

A helper agent sorted the same commits without my view of the code and counts state and interaction as
7 of 34 items; I count 11 of 36. Before reading the history I had expected few fixes in the small helper
modules (`view-before-history.md`, written before I read a commit message); they have the most.

## Deliberate slips in the prototype (`review/mutants.py`)

Eighteen slips, one at a time, in `reaction.rs`. Who notices: the recording, an assertion of the seven
suites, one of the six unit tests of `reaction.rs`. The first three were run by the opposing reviewer.

| Slip | Controllers that differ | of them in scenarios | Tests that fail | Unit tests |
|---|---|---|---|---|
| A command whose first window is fine has no level | 1 | 0 | 0 | pass |
| A command never forbids a cut ahead of the feedback | 20 | 20 | 1 | pass |
| A command always forbids a cut ahead | 1 | 0 | 0 | pass |
| The end of a wait that was earlier is moved to now (cannot change a decision, as far as I see) | 0 | 0 | 0 | pass |
| A second command forgets the waits of the first | 0 | 0 | 0 | pass |
| A command that hardly lowers the rate replaces the wait of a cut | 0 | 0 | 0 | pass |
| A receding violation is judged again from the old severity | 45 | 1 | 1 | fail |
| A receding violation keeps the old peak | 163 | 11 | 0 | pass |
| The end of an episode keeps the severities of its cuts | 98 | 39 | 1 | pass |
| A hold keeps the severities | 0 | 0 | 0 | pass |
| The wait begins with the cut, not when the rate has arrived | 117 | 6 | 1 | pass |
| A command below the target of a descent does not end it | 0 | 0 | 0 | pass |
| A cut ahead of the feedback is not remembered as one | 313 | 44 | 1 | fail |
| A cut limited by the floor is not remembered as one | 6 | 1 | 1 | pass |
| The first window after a command counts as worse (cannot change a decision, as far as I see) | 0 | 0 | 0 | pass |
| Only the constraint that cut keeps its peak | 20 | 0 | 0 | pass |
| The rate before the violation is looked up again in every window | 172 | 47 | 1 | pass |
| A wait that is over can begin again (the fault of 8fd36157) | 4 | 4 | 0 | pass |

Of 18 slips the recording notices 12, an assertion 7, a unit test 2; 6 change nothing that is
recorded or tested. Two of those cannot change a decision. The other four concern a command or a hold that
comes soon after a cut, which no test has.
