-- sma_trend as a Lua script: the same decisions as the built-in
-- `sma_trend` (crates/strategy/src/builtin/sma_trend.rs) and as
-- strategies/sma_trend.rhai, so a backtest of any of them gives the same
-- fills. A worked example of the Lua API; see
-- crates/strategy/src/script/lua.rs for the reference.
--
-- Long while the close is above the mean of the last `sma_period` closes
-- (current bar included) by more than `band_pct`; cash below it by more
-- than `band_pct`. Buys spend `quote_amount` (quote budget, market);
-- sells sell the whole lot-rounded holding.
--
-- Params (strategy.params, beside `script`):
--   coin = "binance:BTCUSDT"   sma_period = 20   quote_amount = "1000"
--   band_pct = "0.01" (optional)   fee = "0.001"   slippage_bps = "5"
-- fee and slippage_bps are required like the built-in's, so the config
-- states its costs; decisions don't use them.
--
-- Money is a decimal (dec("0.001")), never a Lua float: a float literal
-- refuses the script.

local function band_pct(p)
  if p.band_pct ~= nil then return dec(p.band_pct) end
  return dec(0)
end

function check_params(p)
  instrument_id(p.coin)
  if math.type(p.sma_period) ~= "integer" or p.sma_period < 1 then
    error("sma_period must be an integer >= 1")
  end
  if dec(p.quote_amount) <= 0 then error("quote_amount must be positive") end
  local band = band_pct(p)
  if band < 0 or band >= 1 then error("band_pct must be in [0, 1)") end
  local fee = dec(p.fee)
  if fee < 0 or fee >= 1 then error("fee must be in [0, 1)") end
  local slip = dec(p.slippage_bps)
  if slip < 0 or slip >= 10000 then error("slippage_bps must be in [0, 10000)") end
end

function on_candle(ctx, c)
  local p = ctx.params
  local coin = instrument_id(p.coin)
  -- An order still working would be doubled by deciding again.
  if c.instrument ~= coin or #ctx:open_orders(coin) > 0 then return end

  -- Only the newest n bars: cheaper than the whole history.
  local n = p.sma_period
  local hist = ctx:history(coin, n)
  if #hist < n then return end
  local sum = dec(0)
  for i = 1, n do sum = sum + hist[i].close end
  local sma = sum / n

  -- Units held, if a sell of them passes the venue's filters; otherwise
  -- cash (flat, or dust a base fee left behind).
  local inst = ctx:instrument(coin)
  local long = false
  local units = dec(0)
  if inst ~= nil then
    units = inst:round_qty(ctx:position(coin).qty)
    long = inst:market_ok(units, c.close, "sell")
  end

  local band = band_pct(p)
  if not long and c.close > sma * (1 + band) then
    return market_buy_quote(coin, dec(p.quote_amount))
  end
  if long and c.close < sma * (1 - band) then
    return market_sell(coin, units)
  end
end

-- Stateless: decisions come from history and the books, both rebuilt on
-- a restart, so any saved state is accepted as is.
function restore(saved, ctx) end
