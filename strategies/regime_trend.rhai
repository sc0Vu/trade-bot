// regime_trend: sma_trend gated by market-wide series. A worked example
// of `ctx.indicator`; edge unverified.
//
// Long while the close is above the mean of the last `sma_period` closes
// (as sma_trend), but only while the market regime is calm:
//   - VIX (series "vix") at or below `vix_max`, and
//   - the S&P 500 (series "sp500") at or above the mean of its last
//     `sp500_days` known closes, and
//   - optional: VIX over the 3-month VIX (series "vix3m") at or below
//     `vix_term_max` (e.g. "1": an inverted term structure, near-term
//     fear above longer-term, is risk-off). Absent = not checked.
// Risk-off (any fails) → no new buys, and a holding is sold.
//
// A missing or stale reading counts as risk-off: no buys without data.
// "Stale" = the newest value describes a day more than `max_age_days`
// before now; a source that stopped publishing must not leave an old
// calm reading in charge. So a run or backtest that delivers no indicator
// events never buys.
//
// Values arrive at the time they became known, never the day they
// describe (ctx.indicator is lookahead-safe as delivered).
//
// Params (strategy.params, beside `script`):
//   coin = "binance:BTCUSDT"   sma_period = 50   quote_amount = "1000"
//   vix_max = "25"   sp500_days = 200   max_age_days = 5
//   vix_term_max = "1"   (optional; needs the "vix3m" series)
//   fee = "0.001"   slippage_bps = "5"   (stated costs, unused)

fn check_params(p) {
    instrument_id(p.coin);
    if type_of(p.sma_period) != "i64" || p.sma_period < 1 {
        throw "sma_period must be an integer >= 1";
    }
    if type_of(p.sp500_days) != "i64" || p.sp500_days < 1 {
        throw "sp500_days must be an integer >= 1";
    }
    if type_of(p.max_age_days) != "i64" || p.max_age_days < 1 {
        throw "max_age_days must be an integer >= 1";
    }
    if parse_decimal(p.vix_max) <= 0 { throw "vix_max must be positive"; }
    if "vix_term_max" in p && parse_decimal(p.vix_term_max) <= 0 {
        throw "vix_term_max must be positive";
    }
    if parse_decimal(p.quote_amount) <= 0 { throw "quote_amount must be positive"; }
    let fee = parse_decimal(p.fee);
    if fee < 0 || fee >= 1 { throw "fee must be in [0, 1)"; }
    let slip = parse_decimal(p.slippage_bps);
    if slip < 0 || slip >= 10000 { throw "slippage_bps must be in [0, 10000)"; }
}

// Whether a reading exists and describes a day recent enough.
fn fresh(ctx, v, max_age_days) {
    type_of(v) != "()" && ctx.now - v.day <= max_age_days * 86400000
}

// true when both gates pass on fresh data.
fn calm(ctx, p) {
    let vix = ctx.indicator("vix");
    if !fresh(ctx, vix, p.max_age_days) || vix.value > parse_decimal(p.vix_max) {
        return false;
    }
    if "vix_term_max" in p {
        let three = ctx.indicator("vix3m");
        if !fresh(ctx, three, p.max_age_days) || three.value <= 0
            || vix.value > three.value * parse_decimal(p.vix_term_max) {
            return false;
        }
    }
    let n = p.sp500_days;
    let spx = ctx.indicator_history("sp500", n);
    if spx.len() < n || !fresh(ctx, spx[n - 1], p.max_age_days) { return false; }
    let sum = 0;
    for v in spx { sum += v.value; }
    spx[n - 1].value * n >= sum
}

fn on_candle(ctx, c) {
    let p = ctx.params;
    let coin = instrument_id(p.coin);
    if c.instrument != coin || ctx.open_orders(coin).len() > 0 { return; }

    let n = p.sma_period;
    let hist = ctx.history(coin, n);
    if hist.len() < n { return; }
    let sum = 0;
    for b in hist { sum += b.close; }

    let inst = ctx.instrument(coin);
    let units = inst.round_qty(ctx.position(coin).qty);
    let long = inst.market_ok(units, c.close, "sell");
    // As sma_trend with band 0: buy above the average, sell below it (on
    // it: hold either way).
    let above = c.close * n > sum;
    let below = c.close * n < sum;
    let ok = calm(ctx, p);

    if !long && above && ok {
        return market_buy_quote(coin, parse_decimal(p.quote_amount));
    }
    if long && (below || !ok) {
        return market_sell(coin, units);
    }
}

// Stateless: decisions come from history, indicators and the books.
fn restore(saved, ctx) {}
