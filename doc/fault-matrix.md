# Fault-injection matrix

What each order-sending broker does when something breaks between the
bot, its books and the venue, and the test that pins it. Every test runs
offline: canned HTTP replies (`FakeTransport`, `FakeOkx`, eToro's `Fake`
API) and a throwaway SQLite file; a failing database is
`test_db::FailingBooks` (fill writes return a backend error on demand,
everything else reaches the real store).

Every name in the table is a test function in the source tree, checked by
`exchange::fault_matrix::every_listed_test_exists`: rename or delete one and
`make check` fails until this page follows.

## Cases

1. **Crash before submit.** The journal row is written `pending`, the
   process dies before the order goes out. Restart: reconcile finds no such
   order, closes the row, books nothing. (At exit an unanswered submit is
   left pending instead: it may still land.)
2. **Timeout after the venue accepted.** The submit errors (no reply, 5xx)
   but the order exists. Reconcile finds it by client id (or venue id),
   books its fills, closes the row.
3. **Duplicate fill delivery.** The same venue trade is read twice (a
   reconcile after the run already booked it, a crash before the row
   closed). Stored once: trades are unique per (instrument, venue trade id).
4. **Partial fill, then restart.** Reconcile cancels the working rest, waits
   until the trades sum to the executed quantity, books them, closes the
   row: the position is what executed, nothing more.
5. **Cancel/fill race.** The cancel lands after (part of) the order filled.
   The executed quantity is booked once; the cancelled rest is never
   counted.
6. **Database fails after a venue fill.** The fill can't be stored: settle
   errors, the run stops (it is not an order rejection), the row stays
   open. Next start: reconcile reads the order again, books the fill, and
   hands it to the strategy's `on_fill` with the first decision event.
7. **User stream / WebSocket loss.** Fills still settle over REST; the bar
   feed reconnects and backfills the gap.
8. **Unknown own-tagged order on the venue** (a `tb…` order not in these
   books: another database or instance). Start refused, or cancelled with
   `--cancel-orphans`; never adopted.

## Matrix

| Case | Binance spot | Binance USDⓈ-M | OKX spot | eToro | Paper books (local paper runs) | Shared (engine, storage, feed) |
|---|---|---|---|---|---|---|
| 1 crash before submit | `submit_that_never_reached_binance_is_closed`<br>`exit_leaves_an_unanswered_submit_for_the_next_startup` | `startup_closes_a_submit_that_never_reached_binance`<br>`exit_leaves_an_unanswered_submit_for_the_next_startup` | `a_submit_that_never_reached_okx_is_closed_at_startup_only`<br>`a_stop_without_its_algo_id` | `a_row_without_an_id_is_closed_and_an_untouched_account_starts` | n/a: no venue; a working order dies with the process (not kept, see 4) | |
| 2 timeout after accept | `lost_submit_reply_leaves_order_pending`<br>`pending_order_whose_reply_was_lost_is_found_by_client_id` | `startup_recovers_lost_orders_and_refuses_orphans` | `refused_submit_closes_lost_reply_stays_pending`<br>`a_pending_order_whose_reply_was_lost_is_found_by_client_id` | `submit_failures_split_by_what_etoro_answered`<br>`an_accepted_submit_whose_reply_was_lost_refuses_the_start` (no client-id lookup, see notes) | n/a: no venue | |
| 3 duplicate fill | `trade_already_in_books_is_not_reported_twice`<br>`fills_already_in_the_books_are_not_counted_again`<br>`partial_fills_are_reported_once_each` | `a_trade_already_in_the_books_is_not_recovered_again`<br>`a_short_round_trip_lands_in_the_books` (funding re-read) | `a_fill_already_in_the_books_is_not_recovered_again`<br>`partial_fills_are_reported_once_each` | `a_fill_already_in_the_books_is_not_recovered_again`<br>`reconcile_books_a_close_made_outside_the_bot` (second start books nothing) | fills come from the in-process broker, once; credits keyed per event: `a_paper_credit_is_booked_once` | `venue_fill_is_recorded_once` |
| 4 partial fill, restart | `working_order_is_cancelled_and_its_partial_fill_kept` | `a_working_order_is_cancelled_and_its_partial_fill_kept` | `a_working_order_is_cancelled_and_its_fills_recovered` | `a_waiting_order_is_cancelled_at_restart_with_nothing_booked`<br>`a_close_queued_for_the_open_survives_a_restart` (eToro executes an order whole, see notes) | working orders are not kept: `a_restarted_broker_resumes_from_its_books` | |
| 5 cancel/fill race | `a_fill_that_beat_the_cancel_is_kept_and_the_rest_dropped`<br>`order_that_filled_as_the_cancel_went_out_is_fine`<br>`cancel_is_polled_until_closed` | `an_order_that_filled_as_the_cancel_went_out_is_booked_whole` | `an_order_that_filled_as_the_cancel_went_out_is_booked_whole`<br>`cancel_after_the_trigger_cancels_the_placed_order`<br>`cancel_is_polled_until_ended` | `a_cancel_that_lost_the_race_to_a_trigger_reports_the_fill_once`<br>`a_triggered_mit_is_found_through_its_execution` | n/a: a paper cancel takes effect at once, in process | `strategy_sees_orders_still_being_cancelled` |
| 6 DB fails after fill | `a_fill_the_books_failed_to_store_is_recovered_at_the_next_start`<br>`recovered_fills_are_handed_over_once` | `a_fill_the_books_failed_to_store_is_recovered_at_the_next_start` | `a_fill_the_books_failed_to_store_is_recovered_at_the_next_start` | `a_fill_the_books_failed_to_store_is_recovered_at_the_next_start` | `a_failed_step_write_stops_the_run_and_the_restart_resumes_whole`<br>`a_paper_step_lands_whole_or_not_at_all` | `a_books_failure_in_settle_stops_the_run`<br>`recovered_fills_arrive_with_the_first_decision_event`<br>`fills_booked_after_the_saved_mark_reach_the_strategy` |
| 7 stream / ws loss | `stream_outage_polls_every_order`<br>`refused_subscribe_is_never_live`<br>`new_and_cancelled_orders_are_polled_without_an_event` | no user stream: every working order is polled each settle, `a_short_round_trip_lands_in_the_books` | no user stream: polled each settle, `market_buy_round_trip`; ws `a_connection_that_stops_answering_pings_is_an_error` | private stream only refines fees: `the_demo_round_trip_lands_in_the_books` (none), `a_market_close_takes_the_feeds_fee`; REST bars `a_failed_poll_is_retried_before_the_next_bar` | fills local; feed as shared | `reconnect_backfills_the_gap_newest_as_decision`<br>`failed_connects_back_off`<br>`gives_up_after_the_outage_limit`<br>`stalled_feed_is_an_error`<br>`a_silent_connection_is_an_error_whatever_the_interval` |
| 8 orphan `tb…` order | `startup_refuses_bot_orders_missing_from_the_books`<br>`cancel_orphans_cancels_only_this_bots_unknown_orders`<br>`startup_tolerates_orders_placed_by_others` | `startup_recovers_lost_orders_and_refuses_orphans` | `orphans_are_refused_or_cancelled` | n/a: positions carry no client tag; units the books don't hold refuse the start: `an_accepted_submit_whose_reply_was_lost_refuses_the_start`, `the_account_must_match_the_books_both_ways` | n/a: no venue | |

Some names repeat across venues (`a_fill_the_books_failed_to_store_is_recovered_at_the_next_start`
is in `binance/reconcile.rs`, `binance/usdm_live.rs`, `okx/reconcile.rs` and
`etoro/broker.rs`); the column says which.

## Notes

- **eToro has no client-id lookup.** Its order lookup by request id
  answers 404 (demo, 2026-11-18), so a row without eToro's order id can't
  be found and reconcile closes it. A submit that timed out after eToro
  opened the position (case 2) then shows as units the account holds and
  the books don't, and the start is refused for a person to sort out:
  never adopted, never sold blind. The same account comparison stands in
  for the orphan scan (case 8): eToro positions carry no tag of ours.
- **eToro executes an order whole** into positions; there is no partly
  filled working state to cancel the rest of (case 4). What can be left
  working is a `mit` waiting for its trigger (cancelled at restart) or a
  close queued for the market's open (kept and taken over by the next run).
- **eToro's cancel race** is a `mit` that triggered before the cancel: its
  own lookup stays "waiting" forever, the position it opened is found
  through the execution order, and the fill is reported once.
- **Paper books** have no venue, so cases 1, 2, 5 and 8 can't arise; a
  failed step write (case 6) loses only what the stopped process alone
  held, and the restart resumes from the last whole step.
- **Not covered:** a crash *between* storing a fill and closing its row is
  case 3 (the re-read books nothing twice); a database lost entirely is the
  orphan case (8) plus the books-vs-account checks at start.
