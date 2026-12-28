// pre_fomc: research script behind a published result (site/results.json,
// "pre-fomc-drift-spy"), not an example to run. Lucca & Moench's
// pre-FOMC announcement drift: hold the coin from `hours_before` hours
// before each scheduled FOMC statement until `lead_minutes` before it,
// flat otherwise.
//
// Not lookahead: the dates come from the Fed's meeting calendar, published
// a year or more ahead (params.toml beside this script). The 2:00 p.m. New
// York release time is the Fed's standing practice, checked on every
// statement in the list. The script reads no price past the current bar.
//
// Rule at each bar close: the next bar opens at ctx.now + 1 ms (a market
// order fills there); long if that open falls in [A − hours_before,
// A − lead_minutes) for some announcement A, else flat. On eToro's 1h SPY
// bars, hours_before 24 and lead_minutes 60 buy at the 14:00 New York open
// the day before and sell at the 13:00 open on the day; on daily bars
// (17:00 New York opens) the same params hold from 17:00 the day before to
// 17:00 on the day, the announcement's reaction included.
//
// Params: coin, quote_amount, announcements (UTC instants
// "YYYY-MM-DDTHH:MMZ"), hours_before (1..=240), lead_minutes (0..=600).
// fee, slippage_bps: stated costs, unused.

// Days since 1970-01-01 of a civil date (Hinnant's days_from_civil).
fn days_from_civil(y, m, d) {
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 / 400 } else { (y2 - 399) / 400 };
    let yoe = y2 - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

// "YYYY-MM-DDTHH:MMZ" → ms since the epoch; throws on any other shape.
fn instant_ms(s) {
    if type_of(s) != "string" || s.len() != 17 || s[4] != '-' || s[7] != '-'
        || s[10] != 'T' || s[13] != ':' || s[16] != 'Z' {
        throw `announcement ${s} is not YYYY-MM-DDTHH:MMZ`;
    }
    let y = parse_int(s.sub_string(0, 4));
    let mo = parse_int(s.sub_string(5, 2));
    let d = parse_int(s.sub_string(8, 2));
    let h = parse_int(s.sub_string(11, 2));
    let mi = parse_int(s.sub_string(14, 2));
    if mo < 1 || mo > 12 || d < 1 || d > 31 || h > 23 || mi > 59 {
        throw `announcement ${s} is out of range`;
    }
    days_from_civil(y, mo, d) * 86400000 + h * 3600000 + mi * 60000
}

fn check_params(p) {
    instrument_id(p.coin);
    if parse_decimal(p.quote_amount) <= 0 { throw "quote_amount must be positive"; }
    if type_of(p.announcements) != "array" || p.announcements.len() == 0 {
        throw "announcements must be a non-empty list";
    }
    let last = 0;
    let first = true;
    for a in p.announcements {
        let t = instant_ms(a);
        if !first && t <= last { throw "announcements must be in time order"; }
        last = t;
        first = false;
    }
    if type_of(p.hours_before) != "i64" || p.hours_before < 1 || p.hours_before > 240 {
        throw "hours_before must be an integer in 1..=240";
    }
    if type_of(p.lead_minutes) != "i64" || p.lead_minutes < 0 || p.lead_minutes > 600 {
        throw "lead_minutes must be an integer in 0..=600";
    }
    if p.hours_before * 60 <= p.lead_minutes { throw "hours_before must exceed lead_minutes"; }
    let fee = parse_decimal(p.fee);
    if fee < 0 || fee >= 1 { throw "fee must be in [0, 1)"; }
    let slip = parse_decimal(p.slippage_bps);
    if slip < 0 || slip >= 10000 { throw "slippage_bps must be in [0, 10000)"; }
}

// True when a bar opening at `t` lies in some announcement's window.
fn in_window(p, t) {
    let before = p.hours_before * 3600000;
    let lead = p.lead_minutes * 60000;
    for a in p.announcements {
        let at = instant_ms(a);
        if t < at - before { return false; } // list in time order: none later fits
        if t < at - lead { return true; }
    }
    false
}

fn on_candle(ctx, c) {
    let p = ctx.params;
    let coin = instrument_id(p.coin);
    if c.instrument != coin || ctx.open_orders(coin).len() > 0 { return; }
    let inst = ctx.instrument(coin);
    let units = inst.round_qty(ctx.position(coin).qty);
    let long = inst.market_ok(units, c.close, "sell");
    let want = in_window(p, ctx.now + 1);
    if want && !long {
        return market_buy_quote(coin, parse_decimal(p.quote_amount));
    }
    if !want && long { return market_sell(coin, units); }
}

// Stateless: decisions come from the clock, the calendar and the books.
fn restore(saved, ctx) {}
