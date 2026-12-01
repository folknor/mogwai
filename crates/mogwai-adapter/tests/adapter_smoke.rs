// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! Ignored execution transport smoke test for the mogwai execution client.
//!
//! It uses the shared self-contained HTTP and WebSocket stub (`tests/common`)
//! that speaks enough of the mogwai protocol to verify the public adapter path:
//! start, connect, submit, drain execution events - and that the fill maps to
//! the right order/qty/price/venue, not merely the right event variant.

use crate::common;

use std::{
    cell::RefCell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use common::{
    StubState, assert_owns_a_fresh_exec_sink, bound_stub, cached_activation_trailing_stop,
    cached_dormant_trailing_stop, cached_order, cached_stop_limit, cached_stop_market,
    cached_trailing_stop, connected_exec_client, instrument_id, next_exec_event, submit_command,
};
use mogwai_adapter::{
    MOGWAI_VENUE, MogwaiDataClient, MogwaiDataClientConfig, MogwaiExecClientConfig,
    MogwaiExecutionClient,
};
use nautilus_common::{
    cache::Cache,
    clients::{DataClient, ExecutionClient},
    live::runner::{replace_data_event_sender, replace_exec_event_sender},
    messages::{
        DataEvent, ExecutionEvent,
        execution::{ModifyOrder, SubmitOrder},
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_live::ExecutionClientCore;
use nautilus_model::{
    enums::{ContingencyType, OmsType, OrderStatus, OrderType, TriggerType},
    events::OrderEventAny,
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId,
        Symbol, TraderId, VenueOrderId,
    },
    instruments::{CryptoPerpetual, InstrumentAny},
    orders::Order,
    types::{Currency, Money, Price, Quantity},
};
use tokio::sync::mpsc::unbounded_channel;

#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn connect_seeds_initial_account_state() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let client = connected_exec_client(base_url, Rc::clone(&cache), &mut sink_rx).await;
    assert!(client.get_account().is_some(), "account registered");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_cash_configured_client_still_connects_to_a_futures_run() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;
    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);
    let client = connected_exec_client(
        base_url,
        Rc::new(RefCell::new(Cache::default())),
        &mut sink_rx,
    )
    .await;
    assert!(client.is_connected());
}

/// The two legs of one host disclose one callsign, and it is this process's.
///
/// This is the property `process_callsign`'s whole design rests on, and until
/// this test it had no end-to-end coverage at all: `MogwaiDataClientConfig` and
/// `MogwaiExecClientConfig` both default `callsign` to it, `ws_url` appends it,
/// and `StubState::ws_requests` records the request line precisely so a
/// disclosure is assertable - but every socket assertion in these four binaries
/// read that list for `account=` and nothing read it for `callsign=`. Making
/// `default_callsign` return `None` left every one of them green.
///
/// What breaks without it is not this test's stub, which admits everyone: the
/// venue compares the identity presented by each account connection, so a
/// nautilus host, which holds two sockets on one account by construction, would disconnect
/// its own data leg the instant its execution leg dialled. That failure is
/// invisible from either client's own side, which is why the assertion has to
/// be on what crossed the wire.
///
/// Three things, and each is separately losable. The parameter is present on
/// both upgrades; the two values are equal, which is the anti-eviction property
/// itself; and the value is wire-legal by the venue's own rule, because the
/// URL is built by concatenation and a callsign needing percent-encoding would
/// fail as an unreadable 400 from inside the reconnect loop.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn both_legs_disclose_one_process_callsign_on_the_upgrade() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    // The exec leg, built exactly as every other test in this module builds one,
    // so what is asserted here is the default a host gets rather than a fixture.
    let (exec_tx, mut exec_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(exec_tx);
    let _exec = connected_exec_client(
        base_url.clone(),
        Rc::new(RefCell::new(Cache::default())),
        &mut exec_rx,
    )
    .await;

    // ...and the data leg of the same host, on the same ledger. `callsign` is
    // left at its default on purpose: stating it would test the fixture.
    let (data_tx, _data_rx) = unbounded_channel::<DataEvent>();
    replace_data_event_sender(data_tx);
    let mut data = MogwaiDataClient::new(
        ClientId::from("MOGWAI-DATA"),
        MogwaiDataClientConfig {
            account_id: AccountId::from("MOGWAI-001"),
            base_url,
            ..MogwaiDataClientConfig::default()
        },
    )
    .expect("data client builds");
    data.start().expect("start grabs the data-event sink");
    common::connect_with_deadline(data.connect())
        .await
        .expect("the data leg connects");

    // Polled, not read on the next line: `ws_requests` is written by the stub's
    // per-connection handler tasks, so an empty or short list means "not
    // recorded yet" exactly as readily as "never sent". The two seconds are a
    // failure deadline, not a wait this test spends on its passing path.
    let deadline = Instant::now() + Duration::from_secs(2);
    let requests = loop {
        let seen = state.ws_requests.lock().expect("ws request mutex").clone();
        if seen.len() >= 2 || Instant::now() >= deadline {
            break seen;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        requests.len() >= 2,
        "both legs must have upgraded, or there is no pair to compare: {requests:?}"
    );

    let callsigns: Vec<String> = requests
        .iter()
        .map(|line| {
            callsign_query_value(line)
                .unwrap_or_else(|| panic!("every upgrade must disclose a callsign: {line}"))
        })
        .collect();
    let first = &callsigns[0];
    assert!(
        callsigns.iter().all(|callsign| callsign == first),
        "the two legs of one process present one identity; differing \
         callsigns make the venue evict one with the other: {callsigns:?}"
    );
    // Wire-legal by the venue's rule, not by a local charset guess, so the two
    // ends cannot drift on what a URL may carry.
    mogwai_protocol::validate_callsign(first).unwrap_or_else(|reason| {
        panic!("the minted callsign {first:?} is not wire-legal: {reason}")
    });
    // ...and it is this process's own, which is what makes a restarted worker get a
    // fresh identity and reclaim its ledger from the sockets of the dead one. A
    // constant compiled into the adapter would satisfy everything above.
    let expected_prefix = format!("mogwai-{pid}-", pid = std::process::id());
    assert!(
        first.starts_with(&expected_prefix),
        "the callsign must be minted from this process's identity ({expected_prefix}...), got {first:?}"
    );
}

/// One account rides several rivers, as several data clients - the shape the
/// glossary's Account entry describes and the one a finding claimed the public
/// API could not express.
///
/// The finding was closed on the argument that this is expressible, and the
/// argument is not the same thing as it working, so it is measured here. The
/// enforcement that stays is per client: one `MogwaiDataClient` binds one river
/// and refuses every other subscription, because a strategy is single-instrument
/// by settled premise and the adapter is the only layer that can see a strategy
/// at all. What must also be true, or an account carrying two strategies has no
/// forward test, is that a second client under the same account is a second
/// passenger rather than a replacement.
///
/// The callsign is what makes that so, and it is left at its default on purpose:
/// stating one would test the fixture. `process_callsign` mints one per process,
/// sockets sharing a callsign coexist, and a different or absent one evicts the
/// incumbent - so the property being measured is that two independently built
/// clients disclose one identity while naming two rivers under one ledger. State
/// a distinct callsign on either and the venue throws the other off, which is
/// invisible from either client's own side.
///
/// The eviction rule itself is the venue's and is pinned against a real venue in
/// `mogwai-cli`'s socket suite; this stub admits everyone, so what is assertable
/// here is exactly what crossed the wire. That split is stated rather than left
/// to be rediscovered: an assertion here that the second client "was not evicted"
/// would be a claim about the stub.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn one_account_rides_two_rivers_as_two_data_clients() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;
    let (data_tx, _data_rx) = unbounded_channel::<DataEvent>();
    replace_data_event_sender(data_tx);

    let account = AccountId::from("MOGWAI-001");
    let mut clients = Vec::new();
    for (client_id, symbol) in [("MOGWAI-DATA-1", "BTCUSDT"), ("MOGWAI-DATA-2", "ETHUSDT")] {
        let mut client = MogwaiDataClient::new(
            ClientId::from(client_id),
            MogwaiDataClientConfig {
                account_id: account,
                base_url: base_url.clone(),
                symbol: Some(symbol.to_owned()),
                ..MogwaiDataClientConfig::default()
            },
        )
        .unwrap_or_else(|err| panic!("{client_id} builds: {err}"));
        client
            .start()
            .unwrap_or_else(|err| panic!("{client_id} grabs the data-event sink: {err}"));
        common::connect_with_deadline(client.connect())
            .await
            .unwrap_or_else(|err| panic!("{client_id} connects: {err}"));
        clients.push(client);
    }

    // Polled rather than read on the next line, for the reason
    // `both_legs_disclose_one_process_callsign_on_the_upgrade` states: the
    // request lines are written by the stub's per-connection handler tasks, so a
    // short list means "not recorded yet" as readily as "never sent".
    let deadline = Instant::now() + Duration::from_secs(2);
    let requests = loop {
        let seen = state.ws_requests.lock().expect("ws request mutex").clone();
        if seen.len() >= 2 || Instant::now() >= deadline {
            break seen;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        requests.len() >= 2,
        "both clients must have upgraded, or there is no pair to compare: {requests:?}"
    );

    let rivers: Vec<String> = requests
        .iter()
        .map(|line| {
            query_value(line, "symbol")
                .unwrap_or_else(|| panic!("every upgrade names its river: {line}"))
        })
        .collect();
    assert!(
        rivers.contains(&"BTCUSDT".to_owned()) && rivers.contains(&"ETHUSDT".to_owned()),
        "the two clients must board two different rivers, saw {rivers:?}"
    );
    assert!(
        requests
            .iter()
            .all(|line| query_value(line, "account").as_deref() == Some("MOGWAI-001")),
        "both rivers are ridden under the one ledger the orders land on: {requests:?}"
    );
    let callsigns: Vec<String> = requests
        .iter()
        .map(|line| {
            callsign_query_value(line)
                .unwrap_or_else(|| panic!("every upgrade discloses a callsign: {line}"))
        })
        .collect();
    let first = &callsigns[0];
    assert!(
        callsigns.iter().all(|callsign| callsign == first),
        "two clients of one process present one identity, or the venue evicts one with \
         the other and the account rides one river after all: {callsigns:?}"
    );

    drop(clients);
}

/// Reads one `/ws` query parameter out of a recorded request line, exact on the
/// key. The sibling of `callsign_query_value`, and exact for the same reason: a
/// future parameter whose name merely contains this one must not stand in for
/// it.
fn query_value(request_line: &str, key: &str) -> Option<String> {
    request_line
        .split_whitespace()
        .nth(1)?
        .split_once('?')?
        .1
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.to_owned())
        .filter(|value| !value.is_empty())
}

/// Reads `callsign=` out of a recorded `/ws` request line. Deliberately exact on
/// the key rather than a substring search for the word: a future query
/// parameter merely containing it must not stand in for the disclosure.
fn callsign_query_value(request_line: &str) -> Option<String> {
    request_line
        .split_whitespace()
        .nth(1)?
        .split_once('?')?
        .1
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == "callsign")
        .map(|(_, value)| value.to_owned())
        .filter(|value| !value.is_empty())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_submitted_position_id_reaches_the_wire() {
    let state = Arc::new(StubState::default());
    state.ws_exec_frames.lock().unwrap().push(
        r#"{"type":"OrderAccepted","client_order_id":"O-1","venue_order_id":"V-1","ts_event":10}"#
            .into(),
    );
    let base_url = bound_stub(Arc::clone(&state)).await;
    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_order(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(SubmitOrder::new(
            TraderId::from("MOGWAI-001"),
            Some(ClientId::from("MOGWAI-EXEC")),
            StrategyId::from("S-001"),
            instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            None,
            Some(PositionId::from("BTCUSDT-7")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    // Drained to a deadline, the same discipline as
    // `an_order_list_reaches_the_wire_as_linked_legs`, which asks the same
    // question of the same list. This used to drain two execution events and
    // then read `ws_client_messages` once, which was safe - the accept can only
    // exist because the submit crossed - but safe by an inference about the
    // stub's reply rather than by observing the thing asserted on, and the two
    // tests then answered "did this field reach the wire" two different ways.
    // The inference also breaks silently for any future fixture that acks
    // without echoing, at which point the read races the writer task.
    let deadline = Instant::now() + Duration::from_secs(2);
    let submit = loop {
        let found = state
            .ws_client_messages
            .lock()
            .expect("ws client messages mutex")
            .iter()
            .find(|message| message.contains("SubmitOrder"))
            .cloned();
        if let Some(submit) = found {
            break submit;
        }
        assert!(
            Instant::now() < deadline,
            "the client never put a SubmitOrder on the wire: {:?}",
            state
                .ws_client_messages
                .lock()
                .expect("ws client messages mutex")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(submit.contains(r#""position_id":"BTCUSDT-7""#), "{submit}");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn adapter_submit_drives_live_exec_events() {
    // The exec WS leg replies to the client's `SubmitOrder` with accept, fill
    // and account frames. The fill names order `O-1`, venue id `V-1`, qty `1`,
    // price `100.00`; the account snapshot carries a `9900` USDT balance.
    let state = Arc::new(StubState::default());
    {
        let mut frames = state.ws_exec_frames.lock().expect("ws exec frames mutex");
        frames.push(
            r#"{"type":"OrderAccepted","client_order_id":"O-1","venue_order_id":"V-1","ts_event":10}"#
                .to_string(),
        );
        frames.push(
            r#"{"type":"OrderFilled","client_order_id":"O-1","venue_order_id":"V-1","trade_id":"T-1","symbol":"BTCUSDT","side":"Buy","last_qty":"1","last_px":"100.00","leaves_qty":"0","commission":"0","commission_currency":"USDT","liquidity_side":"taker","ts_event":11}"#
                .to_string(),
        );
        frames.push(
            r#"{"type":"AccountState","account_id":"MOGWAI-001","balances":[{"currency":"USDT","total":"9900","free":"9900","locked":"0"}],"positions":[{"symbol":"BTCUSDT","quantity":"1","avg_px":"100.00"}],"order":{"ledger":"stub","revision":12},"ts_event":12}"#
                .to_string(),
        );
    }
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_order(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(SubmitOrder::new(
            TraderId::from("MOGWAI-001"),
            Some(ClientId::from("MOGWAI-EXEC")),
            StrategyId::from("S-001"),
            instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("submit order");

    let timeout = Duration::from_secs(2);
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the local OrderSubmitted").await,
        ExecutionEvent::Order(OrderEventAny::Submitted(_))
    ));

    match next_exec_event(&mut sink_rx, timeout, "the venue's OrderAccepted").await {
        ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => {
            assert_eq!(accepted.client_order_id, order.client_order_id());
            assert_eq!(accepted.venue_order_id, VenueOrderId::from("V-1"));
        }
        other => panic!("expected an OrderAccepted, got {other:?}"),
    }

    // The fill must map onto the right order, venue id, instrument, qty, price -
    // a mis-mapped fill (wrong order, wrong scale, dropped venue id) would still
    // be a `Filled` variant but is caught here.
    match next_exec_event(&mut sink_rx, timeout, "the venue's OrderFilled").await {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
            assert_eq!(fill.client_order_id, order.client_order_id());
            assert_eq!(fill.venue_order_id, VenueOrderId::from("V-1"));
            assert_eq!(fill.instrument_id, instrument_id());
            assert_eq!(fill.instrument_id.venue, *MOGWAI_VENUE);
            assert_eq!(fill.last_qty, Quantity::from("1"));
            assert_eq!(fill.last_px, Price::from("100.00"));
            // The venue charged nothing and said so: a known zero in the
            // currency it named, not an absent commission. The fill report
            // reconciliation rebuilds for the same row carries the same zero.
            assert_eq!(
                fill.commission,
                Some(Money::zero(Currency::USDT())),
                "a venue-reported zero commission reaches nautilus as a zero, not as None"
            );
        }
        other => panic!("expected an OrderFilled, got {other:?}"),
    }

    match next_exec_event(&mut sink_rx, timeout, "the pushed AccountState").await {
        ExecutionEvent::Account(account) => {
            let usdt = account
                .balances
                .iter()
                .find(|b| b.currency.code.as_str() == "USDT")
                .expect("account carries a USDT balance");
            assert_eq!(usdt.total.as_decimal(), rust_decimal::Decimal::from(9900));
        }
        other => panic!("expected an AccountState, got {other:?}"),
    }
}

/// A venue that labels its ledger differently from this client is served, not
/// refused and not silently ignored.
///
/// Both halves of that used to fail. The connect path asserted equality and
/// killed the client; the pushed path dropped every mismatched snapshot, so a
/// client would take its fills while its balances quietly stopped moving. Both
/// were per-account-slot invariants that outlived the slots, and the scope that
/// survives is the connection rather than the venue: a venue does hold several
/// ledgers, one per account id, but a socket names exactly one on its
/// `/ws?account=` upgrade, so the account this connection carries is the only
/// one it can ever see and a label cannot mean it belongs elsewhere. The full
/// argument, and what would have to change first, is in
/// `reference/architecture-runtime.md`.
///
/// The label here is deliberately nothing like the configured `MOGWAI-001`.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn an_account_labelled_differently_is_still_served() {
    let state = Arc::new(StubState::default());
    {
        let mut frames = state.ws_exec_frames.lock().expect("ws exec frames mutex");
        frames.push(
            r#"{"type":"OrderAccepted","client_order_id":"O-1","venue_order_id":"V-1","ts_event":10}"#
                .to_string(),
        );
        frames.push(
            r#"{"type":"OrderFilled","client_order_id":"O-1","venue_order_id":"V-1","trade_id":"T-1","symbol":"BTCUSDT","side":"Buy","last_qty":"1","last_px":"100.00","leaves_qty":"0","commission":"0","commission_currency":"USDT","liquidity_side":"taker","ts_event":11}"#
                .to_string(),
        );
        frames.push(
            r#"{"type":"AccountState","account_id":"SANDBOX-042","balances":[{"currency":"USDT","total":"9900","free":"9900","locked":"0"}],"positions":[{"symbol":"BTCUSDT","quantity":"1","avg_px":"100.00"}],"order":{"ledger":"stub","revision":12},"ts_event":12}"#
                .to_string(),
        );
    }
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_order(&cache);
    // Connecting at all is the first half: this pulls GET /account, which used
    // to be a fatal equality check.
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(SubmitOrder::new(
            TraderId::from("MOGWAI-001"),
            Some(ClientId::from("MOGWAI-EXEC")),
            StrategyId::from("S-001"),
            instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("submit order");

    // Drained to a deadline rather than counted, because `next_exec_event`
    // panics on timeout: a regression that drops the differently-labelled
    // snapshot produces fewer than four events, so the loop died on the panic
    // "execution event arrives" and the written message below was unreachable -
    // the failure named the harness instead of the property. Running out of
    // events is now the loop's normal exit and the assertion does the talking.
    //
    // Selected by balance, and the label is asserted. `9900` is the seeded
    // snapshot's fingerprint against the connect-time snapshot's `10000`, so the
    // right event is picked rather than assumed to be first. The id it carries
    // must be the configured `MOGWAI-001`, not the wire's `SANDBOX-042`: the
    // venue's label is a label and `note_account_label` says so out loud while
    // the client keeps its own id. Asserting the wire id here would pin the
    // opposite of the design; asserting nothing, as this test did, would let a
    // regression propagate the venue's label into every downstream event.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_account = false;
    let mut totals: Vec<String> = Vec::new();
    while !saw_account {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let Ok(Some(event)) = tokio::time::timeout(remaining, sink_rx.recv()).await else {
            break;
        };
        if let ExecutionEvent::Account(account) = event {
            let usdt = account
                .balances
                .iter()
                .find(|b| b.currency.code.as_str() == "USDT")
                .expect("account carries a USDT balance");
            if usdt.total.as_decimal() != rust_decimal::Decimal::from(9900) {
                totals.push(usdt.total.to_string());
                continue;
            }
            assert_eq!(
                account.account_id,
                AccountId::from("MOGWAI-001"),
                "the venue's label is a label: a served snapshot must carry the \
                 CONFIGURED account id, whatever the wire called the ledger"
            );
            saw_account = true;
        }
    }
    assert!(
        saw_account,
        "a differently-labelled account snapshot must reach the sink, not be \
         dropped; saw USDT totals {totals:?}"
    );
}

/// The one test that proves the conditional refusal is actually gone end to
/// end: a real nautilus `StopMarketOrder` through the real `ExecutionClient`,
/// over a real socket, producing `Submitted -> Accepted -> Filled` on the
/// emitter - and, since the translation-boundary fix, no `Triggered` between
/// them, because nautilus has no such state for a market-on-trigger type and
/// forwarding the venue's wire trigger logged "Invalid event for order type"
/// on every stop-out. Before the type landed at all the submit failed at
/// `wire_order_type` and no frame ever left the client.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn adapter_submits_a_stop_market_and_sees_the_fill_with_no_triggered() {
    let state = Arc::new(StubState::default());
    {
        let mut frames = state.ws_exec_frames.lock().expect("ws exec frames mutex");
        frames.push(
            r#"{"type":"OrderAccepted","client_order_id":"O-STOP","venue_order_id":"V-9","ts_event":10}"#
                .to_string(),
        );
        frames.push(
            r#"{"type":"OrderTriggered","client_order_id":"O-STOP","venue_order_id":"V-9","ts_event":11}"#
                .to_string(),
        );
        // Adverse for a sell: the triggering print was 95.00 and the fill lands
        // below it, which is what the band does to a triggered stop-market.
        frames.push(
            r#"{"type":"OrderFilled","client_order_id":"O-STOP","venue_order_id":"V-9","trade_id":"T-9","symbol":"BTCUSDT","side":"Sell","last_qty":"1","last_px":"94.97","leaves_qty":"0","commission":"0","commission_currency":"USDT","liquidity_side":"taker","ts_event":12}"#
                .to_string(),
        );
    }
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_stop_market(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(submit_command(&order, order.init_event().clone()))
        .expect("a stop-market is no longer refused at conversion");

    let timeout = Duration::from_secs(2);
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the stop-market's OrderSubmitted").await,
        ExecutionEvent::Order(OrderEventAny::Submitted(_))
    ));
    match next_exec_event(&mut sink_rx, timeout, "the stop-market's OrderAccepted").await {
        ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => {
            assert_eq!(accepted.client_order_id, order.client_order_id());
            assert_eq!(accepted.venue_order_id, VenueOrderId::from("V-9"));
        }
        other => panic!("expected an OrderAccepted, got {other:?}"),
    }
    // The venue's wire announced OrderTriggered between the accept and the
    // fill, and surfacing it would be a bug: nautilus has no Triggered state for a
    // stop-market, so forwarding it logged "Invalid event for order type" on
    // every ordinary stop-out. The adapter consumes it, and the next event a
    // host sees after the accept is the fill itself.
    match next_exec_event(&mut sink_rx, timeout, "the fill the trigger produced").await {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
            assert_eq!(fill.client_order_id, order.client_order_id());
            assert_eq!(fill.instrument_id.venue, *MOGWAI_VENUE);
            assert_eq!(fill.last_qty, Quantity::from("1"));
            assert_eq!(fill.last_px, Price::from("94.97"));
        }
        other => panic!("expected the fill the trigger produced, got {other:?}"),
    }
    assert_eq!(
        client.mirrored_order_status(order.client_order_id()),
        Some(OrderStatus::Filled)
    );

    // The trigger price, the reduce-only flag and the type must have crossed
    // the wire, not merely been accepted by the client: a submit that dropped
    // them would still produce the event sequence above against this stub.
    let sent = state
        .ws_client_messages
        .lock()
        .expect("ws client messages mutex")
        .clone();
    let submit = sent
        .iter()
        .find(|text| text.contains("SubmitOrder"))
        .expect("the client sent a SubmitOrder");
    assert!(submit.contains(r#""order_type":"StopMarket""#), "{submit}");
    assert!(submit.contains(r#""trigger_price":"95.00""#), "{submit}");
    assert!(submit.contains(r#""reduce_only":true"#), "{submit}");
}

/// An order list reaching the wire as one `SubmitOrderGroup`, its legs in the
/// list's own order and each carrying its own rule.
///
/// The venue models a linkage rather than a list object, so what has to arrive
/// is each leg's rule: the entry naming what it triggers, the exit naming the
/// entry as its parent. What must never arrive is two separate submits - and this
/// test used to assert exactly that, because the adapter used to send them.
/// Per-leg dispatch lets the entry fill before the exit is admitted, at which
/// point the entry's rule adjusts a sibling that is not on the book and the
/// exit arrives at full size. One frame is what makes the admission atomic, and
/// the venue now refuses a linked bare submit outright.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn an_order_list_reaches_the_wire_as_linked_legs() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let entry = cached_order(&cache);
    let exit = cached_stop_market(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;

    let list_id = OrderListId::from("OL-1");
    let mut entry_init = entry.init_event().clone();
    entry_init.order_list_id = Some(list_id);
    entry_init.contingency_type = Some(ContingencyType::Oto);
    entry_init.linked_order_ids = Some(vec![exit.client_order_id()]);
    let mut exit_init = exit.init_event().clone();
    exit_init.order_list_id = Some(list_id);
    exit_init.parent_order_id = Some(entry.client_order_id());

    let list = nautilus_model::orders::OrderList::new(
        list_id,
        instrument_id(),
        StrategyId::from("S-001"),
        vec![entry.client_order_id(), exit.client_order_id()],
        UnixNanos::default(),
    );
    let cmd = nautilus_common::messages::execution::SubmitOrderList::new(
        TraderId::from("MOGWAI-001"),
        Some(ClientId::from("MOGWAI-EXEC")),
        StrategyId::from("S-001"),
        list,
        vec![entry_init, exit_init],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.submit_order_list(cmd).expect("the list is served");

    // Dispatch is a channel hop to the websocket task, so the assertion drains
    // to a deadline rather than reading the stub once: reading immediately would
    // race the flush, and reading `the next` message would be the same mistake
    // in the other direction.
    let deadline = Instant::now() + Duration::from_secs(2);
    let submits = loop {
        let seen: Vec<String> = state
            .ws_client_messages
            .lock()
            .expect("ws client messages mutex")
            .iter()
            .filter(|text| text.contains("SubmitOrder"))
            .cloned()
            .collect();
        if !seen.is_empty() || Instant::now() >= deadline {
            break seen;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        submits.len(),
        1,
        "the list is ONE frame, not one per leg: {submits:?}"
    );
    let group = &submits[0];
    assert!(
        group.contains(r#""type":"SubmitOrderGroup""#),
        "and it is the group frame: {group}"
    );
    assert!(
        group.contains(r#""contingency":"Oto""#) && group.contains(r#""order_list_id":"OL-1""#),
        "the entry carries its rule and its list: {group}"
    );
    assert!(
        group.contains(r#""parent_order_id":"O-1""#),
        "the exit names the entry as its parent: {group}"
    );
    // Order matters here and is the list's own: a child must follow the parent it
    // names, which is the order nautilus's `OrderList` already puts them in.
    assert!(
        group.find(r#""client_order_id":"O-1""#) < group.find(r#""client_order_id":"O-STOP""#),
        "the legs keep the list's order: {group}"
    );
}

/// A dormant trailing exit stated without a trigger: a price-typed offset, a
/// stated activation price, and nothing else. This used to die at the
/// decode boundary ("conditional order must carry trigger_price"), which made
/// a trailing `strategy.exit` undeployable; the wire now takes the
/// activation-stated form and the venue seeds the trigger at activation, so
/// the frame must reach the venue carrying the activation price and no
/// trigger.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_trigger_less_trailing_stop_with_activation_reaches_the_venue() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_activation_trailing_stop(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(submit_command(&order, order.init_event().clone()))
        .expect("the activation-stated trailing shape is served");

    let deadline = Instant::now() + Duration::from_secs(2);
    let submits = loop {
        let seen: Vec<String> = state
            .ws_client_messages
            .lock()
            .expect("ws client messages mutex")
            .iter()
            .filter(|text| text.contains(r#""type":"SubmitOrder""#))
            .cloned()
            .collect();
        if !seen.is_empty() || Instant::now() >= deadline {
            break seen;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(submits.len(), 1, "the submit reaches the wire: {submits:?}");
    let frame = &submits[0];
    assert!(
        frame.contains(r#""activation_price":"105.00""#),
        "the activation level travels: {frame}"
    );
    assert!(
        !frame.contains("trigger_price"),
        "no trigger is invented for the venue to refuse or obey: {frame}"
    );
}

/// The same dormant trail stating the trigger its trail starts from, which is
/// how a host gets it past nautilus 0.65's risk engine without a cached trade
/// tick. Nautilus reads the pair as dormant; the wire reads a stated trigger as
/// armed on arrival and refuses the pair. The adapter maps it onto the wire's
/// dormant form, so the frame carries the activation and no trigger, exactly
/// as the trigger-less shape does.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_dormant_trailing_stop_stating_its_first_level_reaches_the_venue_dormant() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_dormant_trailing_stop(&cache, Some("104.00"));
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(submit_command(&order, order.init_event().clone()))
        .expect("the trigger at the trail's first level maps onto the dormant form");

    let deadline = Instant::now() + Duration::from_secs(2);
    let submits = loop {
        let seen: Vec<String> = state
            .ws_client_messages
            .lock()
            .expect("ws client messages mutex")
            .iter()
            .filter(|text| text.contains(r#""type":"SubmitOrder""#))
            .cloned()
            .collect();
        if !seen.is_empty() || Instant::now() >= deadline {
            break seen;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(submits.len(), 1, "the submit reaches the wire: {submits:?}");
    let frame = &submits[0];
    assert!(
        frame.contains(r#""activation_price":"105.00""#),
        "the activation level travels: {frame}"
    );
    assert!(
        !frame.contains("trigger_price"),
        "the placeholder trigger is dropped, or the venue would arm the trail on arrival: {frame}"
    );
}

/// A trigger tighter than the trail's first level is a floor nautilus keeps and
/// the wire has no way to state, so dropping it would rest a stop somewhere the
/// strategy did not ask. It is refused before any `OrderSubmitted`.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_dormant_trailing_stop_with_a_tighter_trigger_is_refused_by_name() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_dormant_trailing_stop(&cache, Some("104.50"));
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    let err = client
        .submit_order(submit_command(&order, order.init_event().clone()))
        .expect_err("a trigger above a sell's first level has no wire form")
        .to_string();
    assert!(err.contains("no floor"), "the refusal names why: {err}");
    assert!(
        err.contains("104"),
        "the refusal names the level to state instead: {err}"
    );
    assert_no_exec_event(&mut sink_rx).await;
    assert_eq!(
        client.mirrored_order_status(order.client_order_id()),
        None,
        "a refused submit leaves no mirror record to leak"
    );
}

/// The refusal that remains on a trailing stop, now that the type itself is
/// served: an offset stated in anything but price. The venue trails by an
/// absolute price distance, and converting ticks or basis points needs a
/// reference price the two ends would have to agree on independently - the exact
/// silent disagreement that leaves a stop somewhere neither side intended.
///
/// Per the ordering the convert-first block exists for, it must fail before
/// any `OrderSubmitted` is emitted.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_trailing_offset_the_venue_cannot_read_is_refused_by_name() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_trailing_stop(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    let err = client
        .submit_order(submit_command(&order, order.init_event().clone()))
        .expect_err("a PriceTier offset is unreadable here")
        .to_string();
    assert!(
        err.contains("trailing offset type"),
        "the refusal names the shape it refused: {err}"
    );
    assert!(
        err.contains("absolute price distance"),
        "the refusal names what the venue CAN read: {err}"
    );
    assert!(
        err.contains("state the offset in price"),
        "the refusal names what to do instead: {err}"
    );
    assert_no_exec_event(&mut sink_rx).await;
    assert_eq!(
        client.mirrored_order_status(order.client_order_id()),
        None,
        "a refused submit leaves no mirror record to leak"
    );
}

/// The order-init shapes the venue cannot honor, each refused before any
/// `OrderSubmitted`. Table-driven because the rows are one rule - the venue
/// refuses what it cannot serve rather than serving something else quietly -
/// and because every row is built by mutating a legal init, which is the only
/// way to produce most of these shapes: nautilus' own factory will not
/// assemble them. The market-to-limit row is the exception in kind: nautilus'
/// own `MarketToLimit` constructor builds its init with `price: None` (the
/// limit determined at fill), while this venue's wire has the consumer state
/// the limit the remainder rests at, so the factory-built shape itself is what
/// the rule table refuses. The row pins that model mismatch loudly;
/// `docs/adapter-lifecycle.md` states the host-side workaround.
///
/// The priced-market row is the shape whose refusal used to be the venue's
/// alone: the adapter forwarded the price and let the decode boundary answer,
/// which needs a live socket and reports an adapter-visible defect as a venue
/// rejection. `wire_submit` now runs the venue's own `validate_submit_order` at
/// `SubmitPhase::PreStamp`, so the rows the venue's rule table owns are refused
/// by that one table rather than a second copy. The trigger, trail and
/// quote-quantity rows are the adapter's own checks, for nautilus fields the
/// wire has no counterpart for. The closing assertion below - that nothing
/// reached the venue - covers every row.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn unsupported_init_shapes_are_refused_before_submitted() {
    let state = Arc::new(StubState::default());
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_stop_market(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    let legal = order.init_event().clone();

    let mark_price = {
        let mut init = legal.clone();
        init.trigger_type = Some(TriggerType::MarkPrice);
        init
    };
    let foreign_instrument = {
        let mut init = legal.clone();
        init.trigger_instrument_id =
            Some(InstrumentId::new(Symbol::from("ETHUSDT"), *MOGWAI_VENUE));
        init
    };
    // A linkage with no list to key it by. The four nautilus fields are
    // independent, so this shape assembles - and means nothing, since the venue
    // keys a linkage by `order_list_id`. Refused right here rather than at the venue:
    // a venue-side refusal of something the host could have caught reads to a
    // strategy author as the venue being broken.
    let unkeyed_linkage = {
        let mut init = legal.clone();
        init.contingency_type = Some(ContingencyType::Oco);
        init.linked_order_ids = Some(vec![ClientOrderId::from("O-SIBLING")]);
        init
    };

    // `order_type = Market` beside a price. `MarketOrder`'s own constructors
    // cannot produce this, but `SubmitOrder::new` takes an arbitrary
    // `OrderInitialized` whose fields are all `pub`, so a host reaches it
    // through nautilus' public API with nothing in the way. The trigger fields
    // are cleared because the legal init is a stop: left on, the frame would be
    // refused for carrying a trigger and the price rule would never be reached.
    let priced_market = {
        let mut init = legal.clone();
        init.order_type = OrderType::Market;
        init.trigger_price = None;
        init.trigger_type = None;
        init.price = Some(Price::from("95.00"));
        init
    };

    // A market-to-limit exactly as nautilus' factory builds it: no price, no
    // trigger. The wire requires the consumer-stated limit, so this legal
    // nautilus shape is refused by the same rule table as the rows above.
    let factory_market_to_limit = {
        let mut init = legal.clone();
        init.order_type = OrderType::MarketToLimit;
        init.trigger_price = None;
        init.trigger_type = None;
        init.price = None;
        init
    };

    // A quote-denominated quantity on an instrument nautilus's cache does not
    // hold. The wire sizes in base units, and only a confirmed inverse reads a
    // flagged quantity as its contract quantity, so absence is a refusal. The
    // known non-inverse case and the forwarded inverse are pinned by
    // `a_quote_quantity_is_forwarded_only_for_an_inverse`.
    let quote_quantity_uncached = {
        let mut init = legal.clone();
        init.quote_quantity = true;
        init
    };

    for (label, init, needles) in [
        (
            "a priced market order",
            priced_market,
            [
                "malformed for MOGWAI",
                "Market order must not carry a price",
            ],
        ),
        (
            "a mark-price trigger",
            mark_price,
            ["unsupported", "trigger"],
        ),
        (
            "a foreign trigger instrument",
            foreign_instrument,
            ["unsupported", "tape"],
        ),
        (
            "an unkeyed linkage",
            unkeyed_linkage,
            ["must name its order list", "order_list_id"],
        ),
        (
            "a factory-built market-to-limit",
            factory_market_to_limit,
            [
                "malformed for MOGWAI",
                "MarketToLimit order must carry a price",
            ],
        ),
        (
            "a quote quantity on an uncached instrument",
            quote_quantity_uncached,
            [
                "UNSUPPORTED_QUOTE_QUANTITY",
                "absent from the nautilus cache",
            ],
        ),
    ] {
        let err = client
            .submit_order(submit_command(&order, init))
            .expect_err(label)
            .to_string();
        for needle in needles {
            assert!(
                err.contains(needle),
                "{label}: the refusal names the ruling ({needle}): {err}"
            );
        }
        assert_no_exec_event(&mut sink_rx).await;
    }
    assert!(
        state
            .ws_client_messages
            .lock()
            .expect("ws client messages mutex")
            .iter()
            .all(|text| !text.contains("SubmitOrder")),
        "a refused init must not reach the venue at all"
    );
}

/// A commission in a currency nautilus does not know still emits the fill,
/// with no commission on it. The code is no evidence for the settlement
/// currency, so relabelling the amount as USDT - what the live handler used to
/// do - would book a fee in a denomination the venue never named.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_commission_in_an_unknown_currency_is_absent_not_relabelled() {
    let state = Arc::new(StubState::default());
    {
        let mut frames = state.ws_exec_frames.lock().expect("ws exec frames mutex");
        frames.push(
            r#"{"type":"OrderAccepted","client_order_id":"O-1","venue_order_id":"V-1","ts_event":10}"#
                .to_string(),
        );
        frames.push(
            r#"{"type":"OrderFilled","client_order_id":"O-1","venue_order_id":"V-1","trade_id":"T-1","symbol":"BTCUSDT","side":"Buy","last_qty":"1","last_px":"100.00","leaves_qty":"0","commission":"1.5","commission_currency":"XQZ","liquidity_side":"taker","ts_event":11}"#
                .to_string(),
        );
    }
    let base_url = bound_stub(Arc::clone(&state)).await;
    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_order(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(submit_command(&order, order.init_event().clone()))
        .expect("submit order");

    let timeout = Duration::from_secs(2);
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the local OrderSubmitted").await,
        ExecutionEvent::Order(OrderEventAny::Submitted(_))
    ));
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the venue's OrderAccepted").await,
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    match next_exec_event(&mut sink_rx, timeout, "the venue's OrderFilled").await {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
            assert_eq!(fill.last_qty, Quantity::from("1"));
            assert_eq!(
                fill.commission, None,
                "an unknown commission currency must not be relabelled as the settlement currency"
            );
        }
        other => panic!("expected an OrderFilled, got {other:?}"),
    }
}

/// `BTCUSDT.MOGWAI` as nautilus's cache would hold it, linear or inverse. Only
/// `is_inverse` matters to the quote-quantity rule; the rest is the minimum
/// the checked builder needs.
fn btcusdt_perpetual(is_inverse: bool) -> InstrumentAny {
    let settlement = if is_inverse {
        Currency::BTC()
    } else {
        Currency::USDT()
    };
    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(instrument_id())
            .raw_symbol(Symbol::from("BTCUSDT"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USDT())
            .settlement_currency(settlement)
            .is_inverse(is_inverse)
            .price_precision(2)
            .size_precision(0)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("1"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .expect("BTCUSDT perpetual builds"),
    )
}

/// A quote-denominated quantity reaches the wire only where nautilus itself
/// reads it as the contract quantity. The wire sizes in base units with no
/// denomination flag, so on a non-inverse the number would be misread - a
/// 10,000 USDT buy sent as 10,000 BTC - and is refused before any event. On an
/// inverse the risk and matching engines leave a flagged quantity
/// unconverted, so it is forwarded as stated, and the flag must survive the
/// amend ack: nautilus assigns `OrderUpdated.is_quote_quantity` to the cached
/// order, so restating it as false would silently re-denominate the order.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_quote_quantity_is_forwarded_only_for_an_inverse() {
    // The non-inverse refusal.
    {
        let state = Arc::new(StubState::default());
        let base_url = bound_stub(Arc::clone(&state)).await;
        let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
        replace_exec_event_sender(sink_tx);
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(btcusdt_perpetual(false))
            .expect("cache linear instrument");
        let order = cached_order(&cache);
        let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
        let mut init = order.init_event().clone();
        init.quote_quantity = true;
        let err = client
            .submit_order(submit_command(&order, init))
            .expect_err("a quote quantity on a non-inverse is refused")
            .to_string();
        for needle in [
            "UNSUPPORTED_QUOTE_QUANTITY",
            "non-inverse instrument",
            "set quote_quantity=false",
        ] {
            assert!(err.contains(needle), "the refusal names {needle}: {err}");
        }
        assert_no_exec_event(&mut sink_rx).await;
        assert_eq!(client.mirrored_order_status(order.client_order_id()), None);
        assert!(
            state
                .ws_client_messages
                .lock()
                .expect("ws client messages mutex")
                .iter()
                .all(|text| !text.contains("SubmitOrder")),
            "a refused quote quantity must not reach the venue"
        );
    }

    // The forwarded inverse, through its amend ack.
    let state = Arc::new(StubState::default());
    state
        .ws_exec_frames
        .lock()
        .expect("ws exec frames mutex")
        .push(
        r#"{"type":"OrderAccepted","client_order_id":"O-1","venue_order_id":"V-1","ts_event":10}"#
            .to_string(),
    );
    state
        .ws_modify_frames
        .lock()
        .expect("ws modify frames mutex")
        .push(
            r#"{"type":"OrderUpdated","client_order_id":"O-1","venue_order_id":"V-1","quantity":"1","price":"99.00","leaves_qty":"1","ts_event":12}"#
                .to_string(),
        );
    let base_url = bound_stub(Arc::clone(&state)).await;
    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(btcusdt_perpetual(true))
        .expect("cache inverse instrument");
    let order = cached_order(&cache);
    let unflagged = cached_stop_limit(&cache);
    let client = connected_exec_client(base_url, Rc::clone(&cache), &mut sink_rx).await;
    let mut init = order.init_event().clone();
    init.quote_quantity = true;
    client
        .submit_order(submit_command(&order, init))
        .expect("a quote quantity on an inverse is forwarded");

    let timeout = Duration::from_secs(2);
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the inverse order's OrderSubmitted").await,
        ExecutionEvent::Order(OrderEventAny::Submitted(_))
    ));
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the inverse order's OrderAccepted").await,
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    let submit = state
        .ws_client_messages
        .lock()
        .expect("ws client messages mutex")
        .iter()
        .find(|text| text.contains("SubmitOrder"))
        .cloned()
        .expect("the inverse order reached the venue");
    assert!(
        submit.contains(r#""quantity":"1""#),
        "the flagged contract quantity is forwarded as stated: {submit}"
    );

    client
        .modify_order(ModifyOrder::new(
            TraderId::from("MOGWAI-001"),
            Some(ClientId::from("MOGWAI-EXEC")),
            StrategyId::from("S-001"),
            instrument_id(),
            order.client_order_id(),
            Some(VenueOrderId::from("V-1")),
            None,
            Some(Price::from("99.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("amend dispatches");
    match next_exec_event(&mut sink_rx, timeout, "the inverse order's amend ack").await {
        ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
            assert_eq!(updated.price, Some(Price::from("99.00")));
            assert!(
                updated.is_quote_quantity,
                "the amend ack must restate the order's quote flag, not clear it"
            );
        }
        other => panic!("expected an OrderUpdated, got {other:?}"),
    }

    // An unflagged order on the same client and instrument, so the flag above
    // is the order's own stored state rather than a constant: its amend ack
    // must restate false. The stub replays its frame lists on every command,
    // so they are swapped to this order's before it is submitted.
    *state.ws_exec_frames.lock().expect("ws exec frames mutex") = vec![
        r#"{"type":"OrderAccepted","client_order_id":"O-STOPLIMIT","venue_order_id":"V-7","ts_event":20}"#
            .to_string(),
    ];
    *state.ws_modify_frames.lock().expect("ws modify frames mutex") = vec![
        r#"{"type":"OrderUpdated","client_order_id":"O-STOPLIMIT","venue_order_id":"V-7","quantity":"1","price":"93.00","trigger_price":"96.00","leaves_qty":"1","ts_event":22}"#
            .to_string(),
    ];
    client
        .submit_order(submit_command(&unflagged, unflagged.init_event().clone()))
        .expect("an unflagged order submits");
    assert!(matches!(
        next_exec_event(
            &mut sink_rx,
            timeout,
            "the unflagged order's OrderSubmitted"
        )
        .await,
        ExecutionEvent::Order(OrderEventAny::Submitted(_))
    ));
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the unflagged order's OrderAccepted").await,
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    client
        .modify_order(ModifyOrder::new(
            TraderId::from("MOGWAI-001"),
            Some(ClientId::from("MOGWAI-EXEC")),
            StrategyId::from("S-001"),
            instrument_id(),
            unflagged.client_order_id(),
            Some(VenueOrderId::from("V-7")),
            None,
            Some(Price::from("93.00")),
            Some(Price::from("96.00")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("amend dispatches");
    match next_exec_event(&mut sink_rx, timeout, "the unflagged order's amend ack").await {
        ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
            assert_eq!(updated.client_order_id, unflagged.client_order_id());
            assert!(
                !updated.is_quote_quantity,
                "an unflagged order's amend ack must not acquire the quote flag"
            );
        }
        other => panic!("expected an OrderUpdated, got {other:?}"),
    }
}

/// The mirror regression section 3.5 names: an amend ack recomputes status from
/// fill progress, and with no `Triggered` case a quantity or price amend on a
/// triggered stop-limit walks the mirror back to `Accepted` and desyncs it from
/// the engine for the rest of the run. Nautilus' own FSM keeps
/// `(Triggered, Updated) => Triggered`. The amend ack must also carry the new
/// trigger price, or the amend is unverifiable.
#[tokio::test(flavor = "current_thread")]
#[ignore = "binds a real TCP listener; run in a socket-capable environment"]
async fn a_trigger_amend_on_a_triggered_stop_limit_keeps_it_triggered() {
    let state = Arc::new(StubState::default());
    {
        let mut frames = state.ws_exec_frames.lock().expect("ws exec frames mutex");
        frames.push(
            r#"{"type":"OrderAccepted","client_order_id":"O-STOPLIMIT","venue_order_id":"V-7","ts_event":10}"#
                .to_string(),
        );
        frames.push(
            r#"{"type":"OrderTriggered","client_order_id":"O-STOPLIMIT","venue_order_id":"V-7","ts_event":11}"#
                .to_string(),
        );
    }
    state
        .ws_modify_frames
        .lock()
        .expect("ws modify frames mutex")
        .push(
            r#"{"type":"OrderUpdated","client_order_id":"O-STOPLIMIT","venue_order_id":"V-7","quantity":"1","price":"93.00","trigger_price":"96.00","leaves_qty":"1","ts_event":12}"#
                .to_string(),
        );
    let base_url = bound_stub(Arc::clone(&state)).await;

    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let order = cached_stop_limit(&cache);
    let client = connected_exec_client(base_url, cache, &mut sink_rx).await;
    client
        .submit_order(submit_command(&order, order.init_event().clone()))
        .expect("a stop-limit is no longer refused at conversion");

    let timeout = Duration::from_secs(2);
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the stop-limit's OrderSubmitted").await,
        ExecutionEvent::Order(OrderEventAny::Submitted(_))
    ));
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the stop-limit's OrderAccepted").await,
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));
    assert!(matches!(
        next_exec_event(&mut sink_rx, timeout, "the stop-limit's OrderTriggered").await,
        ExecutionEvent::Order(OrderEventAny::Triggered(_))
    ));
    assert_eq!(
        client.mirrored_order_status(order.client_order_id()),
        Some(OrderStatus::Triggered)
    );

    client
        .modify_order(ModifyOrder::new(
            TraderId::from("MOGWAI-001"),
            Some(ClientId::from("MOGWAI-EXEC")),
            StrategyId::from("S-001"),
            instrument_id(),
            order.client_order_id(),
            Some(VenueOrderId::from("V-7")),
            None,
            Some(Price::from("93.00")),
            Some(Price::from("96.00")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("amend dispatches");

    match next_exec_event(
        &mut sink_rx,
        timeout,
        "the amend ack (OrderUpdated) for the triggered stop-limit",
    )
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
            assert_eq!(
                updated.trigger_price,
                Some(Price::from("96.00")),
                "the ack forwards the venue's new trigger price into nautilus"
            );
            assert_eq!(updated.price, Some(Price::from("93.00")));
        }
        other => panic!("expected an OrderUpdated, got {other:?}"),
    }
    assert_eq!(
        client.mirrored_order_status(order.client_order_id()),
        Some(OrderStatus::Triggered),
        "the amend walked a triggered order back to Accepted"
    );

    let sent = state
        .ws_client_messages
        .lock()
        .expect("ws client messages mutex")
        .clone();
    let modify = sent
        .iter()
        .find(|text| text.contains("ModifyOrder"))
        .expect("the client sent a ModifyOrder");
    assert!(modify.contains(r#""trigger_price":"96.00""#), "{modify}");
}

/// Builds a started-but-unconnected execution client over `cache`, with no
/// socket anywhere: both regressions below are refusals that fire before any
/// transport is touched, which is exactly why they are cheap enough to run in
/// the default sweep rather than behind `#[ignore]`.
fn unconnected_exec_client(cache: Rc<RefCell<Cache>>) -> MogwaiExecutionClient {
    let config = MogwaiExecClientConfig {
        account_id: AccountId::from("MOGWAI-001"),
        base_url: "ws://127.0.0.1:1".into(),
        ..MogwaiExecClientConfig::default()
    };
    let core = ExecutionClientCore::new(
        nautilus_model::identifiers::TraderId::from(mogwai_adapter::DEFAULT_TRADER_ID),
        ClientId::from("MOGWAI-EXEC"),
        *MOGWAI_VENUE,
        OmsType::Netting,
        config.account_id,
        config.account_type,
        None,
        cache,
    );
    MogwaiExecutionClient::new(core, config).expect("client builds")
}

/// A connection with no event sink is deaf, and must refuse.
///
/// The sender is resolved from a `thread_local!` the runner binds, so a client
/// that never ran on a bound thread - not at construction, not at `start()`,
/// not at `connect()` - has no sink at all, and `send_order_event` on a
/// sender-less emitter only logs. A client that connected without one would
/// report success and then drop every accept, fill, cancel and reject the venue
/// pushed, for the whole run, silently.
///
/// Under a node this cannot arise: the factory seeds the sink at creation, on
/// the thread the node bound. The refusal is for a host that builds the client
/// itself, which `MogwaiExecutionClient::new` lets it do.
///
/// This test installs no sender at all - `replace_exec_event_sender` is a
/// `thread_local!` and libtest gives each test its own thread (in every lane,
/// `--test-threads=1` included - see `common`'s header), so the runner slot
/// this test's client reads is genuinely empty. That premise is asserted
/// rather than assumed: were it ever to break, this test would otherwise fail
/// on the error-text assertion below and read as a regression in the guard it
/// is pinning.
#[tokio::test(flavor = "current_thread")]
async fn connect_refuses_a_client_with_no_execution_event_sink() {
    assert_owns_a_fresh_exec_sink();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut client = unconnected_exec_client(cache);
    // start() cannot find a sender on this thread and says so; it is connect()
    // that must refuse rather than proceed deaf.
    client.start().expect("start is not the gate");
    let error = common::connect_with_deadline(client.connect())
        .await
        .expect_err("a deaf connection must be refused, not reported connected");
    assert!(
        error
            .to_string()
            .contains("execution event sender not initialized"),
        "{error}"
    );
}

/// A list that cannot resolve every leg announces no leg.
///
/// `submit_order_list` announces each leg and then dispatches one group frame.
/// Announcing inside the fallible loop meant a leg the cache could not resolve
/// returned after the earlier legs had already been emitted as `OrderSubmitted`
/// and mirrored, and before any frame went out - half a bracket announced, none
/// dispatched, and no reject to end it. The resolve pass now runs to completion
/// before the first announcement.
#[tokio::test(flavor = "current_thread")]
async fn a_list_whose_second_leg_is_unresolvable_announces_neither() {
    assert_owns_a_fresh_exec_sink();
    let (sink_tx, mut sink_rx) = unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sink_tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let entry = cached_order(&cache);
    // Built against a throwaway cache: a well-formed second leg that the
    // client's own cache has never heard of, which is what `get_order` fails on.
    let orphan_cache = Rc::new(RefCell::new(Cache::default()));
    let exit = cached_stop_market(&orphan_cache);

    let mut client = unconnected_exec_client(Rc::clone(&cache));
    // Start it. Without this the emitter holds no sender and every emitted
    // event is swallowed by nautilus's warn - which would leave
    // `assert_no_exec_event` below passing against the defect it exists to
    // catch, with only the mirror assertion doing any work.
    client.start().expect("start installs this thread's sink");

    let list_id = OrderListId::from("OL-1");
    let mut entry_init = entry.init_event().clone();
    entry_init.order_list_id = Some(list_id);
    entry_init.contingency_type = Some(ContingencyType::Oto);
    entry_init.linked_order_ids = Some(vec![exit.client_order_id()]);
    let mut exit_init = exit.init_event().clone();
    exit_init.order_list_id = Some(list_id);
    exit_init.parent_order_id = Some(entry.client_order_id());

    let list = nautilus_model::orders::OrderList::new(
        list_id,
        instrument_id(),
        StrategyId::from("S-001"),
        vec![entry.client_order_id(), exit.client_order_id()],
        UnixNanos::default(),
    );
    let cmd = nautilus_common::messages::execution::SubmitOrderList::new(
        TraderId::from("MOGWAI-001"),
        Some(ClientId::from("MOGWAI-EXEC")),
        StrategyId::from("S-001"),
        list,
        vec![entry_init, exit_init],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let error = client
        .submit_order_list(cmd)
        .expect_err("a leg the cache cannot resolve fails the list");

    assert_no_exec_event(&mut sink_rx).await;
    assert_eq!(
        client.mirrored_order_status(entry.client_order_id()),
        None,
        "and no leg was mirrored either: {error}"
    );
}

/// Asserts nothing reaches the execution sink inside a short window. A refusal
/// that emitted `OrderSubmitted` first would queue an event nautilus then has
/// to apply to an order it has already denied, which is the stray.
async fn assert_no_exec_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>) {
    let stray = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await;
    assert!(
        stray.is_err(),
        "a refused submit emitted an execution event: {stray:?}"
    );
}
