// term_hold: research script behind a published result (site/results.json,
// "vix-term-etf"), not an example to run. Long while VIX / VIX3M is at or
// below `term_max` (both readings fresh), else flat: buy-and-hold that
// steps aside while the VIX curve is inverted. Measured: no edge.
//
// Params: coin, quote_amount, term_max ("1.1"), max_age_days (6).
// Series: --indicators vix,vix3m.

fn check_params(p) {
    instrument_id(p.coin);
    if parse_decimal(p.quote_amount) <= 0 { throw "quote_amount must be positive"; }
    if parse_decimal(p.term_max) <= 0 { throw "term_max must be positive"; }
    if type_of(p.max_age_days) != "i64" || p.max_age_days < 1 {
        throw "max_age_days must be an integer >= 1";
    }
}

fn fresh(ctx, v, d) { type_of(v) != "()" && ctx.now - v.day <= d * 86400000 }

fn on_candle(ctx, c) {
    let p = ctx.params;
    let coin = instrument_id(p.coin);
    if c.instrument != coin || ctx.open_orders(coin).len() > 0 { return; }
    let vix = ctx.indicator("vix");
    let three = ctx.indicator("vix3m");
    let ok = fresh(ctx, vix, p.max_age_days) && fresh(ctx, three, p.max_age_days)
        && vix.value <= three.value * parse_decimal(p.term_max);
    let inst = ctx.instrument(coin);
    let units = inst.round_qty(ctx.position(coin).qty);
    let long = inst.market_ok(units, c.close, "sell");
    if !long && ok { return market_buy_quote(coin, parse_decimal(p.quote_amount)); }
    if long && !ok { return market_sell(coin, units); }
}

// Stateless: decisions come from indicators and the books.
fn restore(saved, ctx) {}
