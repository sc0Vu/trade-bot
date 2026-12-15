// fng: research script behind published results (site/results.json,
// "fng-btc", "fng-btc-walk-forward"), not an example to run. Trades one
// coin on the Crypto Fear & Greed index (series "crypto_fng"). Measured:
// no edge either way.
//
// Contrarian (default): flat and index <= buy_below → buy; long and index
// >= sell_above → sell.
// Momentum (`min_fng` set): long only while index >= min_fng
// (buy_below / sell_above unused).
// Optional trend_period (>= 2): buys only while close > the mean of the
// last trend_period closes; with min_fng, also sells below it.
//
// Params: coin, quote_amount, max_age_days, buy_below, sell_above,
// [min_fng], [trend_period].

fn check_params(p) {
    instrument_id(p.coin);
    if parse_decimal(p.quote_amount) <= 0 { throw "quote_amount must be positive"; }
    for k in ["max_age_days", "buy_below", "sell_above"] {
        if type_of(p[k]) != "i64" { throw k + " must be an integer"; }
    }
    if "min_fng" in p && type_of(p.min_fng) != "i64" { throw "min_fng must be an integer"; }
    if "trend_period" in p && (type_of(p.trend_period) != "i64" || p.trend_period < 2) {
        throw "trend_period must be an integer >= 2";
    }
}

fn fresh(ctx, v, d) { type_of(v) != "()" && ctx.now - v.day <= d * 86400000 }

fn on_candle(ctx, c) {
    let p = ctx.params;
    let coin = instrument_id(p.coin);
    if c.instrument != coin || ctx.open_orders(coin).len() > 0 { return; }
    let f = ctx.indicator("crypto_fng");
    if !fresh(ctx, f, p.max_age_days) { return; }
    let inst = ctx.instrument(coin);
    let units = inst.round_qty(ctx.position(coin).qty);
    let long = inst.market_ok(units, c.close, "sell");
    let trend_ok = true;
    if "trend_period" in p {
        let n = p.trend_period;
        let h = ctx.history(coin, n);
        if h.len() < n { return; }
        let sum = 0;
        for b in h { sum += b.close; }
        trend_ok = c.close * n > sum;
    }
    let v = f.value;
    let buy = v <= p.buy_below && trend_ok;
    let sell = v >= p.sell_above;
    if "min_fng" in p {
        buy = v >= p.min_fng && trend_ok;
        sell = v < p.min_fng || !trend_ok;
    }
    if !long && buy { return market_buy_quote(coin, parse_decimal(p.quote_amount)); }
    if long && sell { return market_sell(coin, units); }
}

// Stateless: decisions come from the index, history and the books.
fn restore(saved, ctx) {}
