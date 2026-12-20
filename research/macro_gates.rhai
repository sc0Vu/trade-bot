// macro_gates: research script behind a published result
// (site/results.json, "macro-gates"), not an example to run. sma_trend
// (band 0) with one macro gate, chosen by `gate`; risk-off = no buys, and
// a holding is sold. Each gate tests one named mechanism:
//   "none"   plain trend (the baseline, same code path)
//   "curve"  10-year minus 3-month Treasury below `curve_min` (an inverted
//            curve has preceded US recessions)
//   "real"   10-year real yield risen more than `real_rise` points over its
//            last `real_days` readings (rising real rates weigh on
//            long-duration assets)
//   "credit" Baa corporate spread over the 10-year above `baa_max` (credit
//            stress; Baa stands in for high yield, cached only from 2023)
// A missing or stale reading (older than `max_age_days`) is risk-off.
//
// Params: coin, sma_period, quote_amount, gate, max_age_days, and the
// gate's own: curve_min ("0"), real_days (60) + real_rise ("0.5"),
// baa_max ("2.5"). fee, slippage_bps: stated costs, unused.
// Series: --indicators curve_10y3m,real_10y,baa10y (as the gate needs).

fn check_params(p) {
    instrument_id(p.coin);
    if type_of(p.sma_period) != "i64" || p.sma_period < 1 {
        throw "sma_period must be an integer >= 1";
    }
    if type_of(p.max_age_days) != "i64" || p.max_age_days < 1 {
        throw "max_age_days must be an integer >= 1";
    }
    if parse_decimal(p.quote_amount) <= 0 { throw "quote_amount must be positive"; }
    let g = p.gate;
    if g == "curve" {
        parse_decimal(p.curve_min);
    } else if g == "real" {
        if type_of(p.real_days) != "i64" || p.real_days < 2 {
            throw "real_days must be an integer >= 2";
        }
        parse_decimal(p.real_rise);
    } else if g == "credit" {
        if parse_decimal(p.baa_max) <= 0 { throw "baa_max must be positive"; }
    } else if g != "none" {
        throw "gate must be none, curve, real or credit";
    }
    let fee = parse_decimal(p.fee);
    if fee < 0 || fee >= 1 { throw "fee must be in [0, 1)"; }
    let slip = parse_decimal(p.slippage_bps);
    if slip < 0 || slip >= 10000 { throw "slippage_bps must be in [0, 10000)"; }
}

fn fresh(ctx, v, d) { type_of(v) != "()" && ctx.now - v.day <= d * 86400000 }

// true when the chosen gate lets the trend trade.
fn open(ctx, p) {
    let g = p.gate;
    if g == "none" { return true; }
    if g == "curve" {
        let v = ctx.indicator("curve_10y3m");
        return fresh(ctx, v, p.max_age_days) && v.value >= parse_decimal(p.curve_min);
    }
    if g == "real" {
        let n = p.real_days;
        let h = ctx.indicator_history("real_10y", n);
        if h.len() < n || !fresh(ctx, h[n - 1], p.max_age_days) { return false; }
        return h[n - 1].value - h[0].value <= parse_decimal(p.real_rise);
    }
    let v = ctx.indicator("baa10y");
    fresh(ctx, v, p.max_age_days) && v.value <= parse_decimal(p.baa_max)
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
    let above = c.close * n > sum;
    let below = c.close * n < sum;
    let ok = open(ctx, p);
    if !long && above && ok {
        return market_buy_quote(coin, parse_decimal(p.quote_amount));
    }
    if long && (below || !ok) { return market_sell(coin, units); }
}

// Stateless: decisions come from history, indicators and the books.
fn restore(saved, ctx) {}
