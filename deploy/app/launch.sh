#!/bin/sh
# TradeBot.app's executable (Contents/MacOS/TradeBot): starts
# `trade-bot console --app` in the background and returns, so the app
# needs no event loop of its own. The console opens its window and stops
# 30 s after the last one closes; opening the app again while it runs just
# opens another window.
#
# Working folder: ~/trade-bot (TRADE_BOT_HOME overrides), shared with the
# command line: data/ (fetch-data's cache) and strategies/ (scripts the
# console edits; the bundled ones are copied in on first start, never
# overwritten). Example params are read from the bundle, so they follow
# the installed version. Log: ~/Library/Logs/trade-bot-console.log.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
resources="$here/../Resources"
home=${TRADE_BOT_HOME:-"$HOME/trade-bot"}
log="$HOME/Library/Logs/trade-bot-console.log"

mkdir -p "$home" "$(dirname "$log")"
cd "$home"
if [ ! -d strategies ]; then
  cp -R "$resources/strategies" strategies
fi
nohup "$here/trade-bot" console --app \
  --examples-dir "$resources/config/examples" >>"$log" 2>&1 &
