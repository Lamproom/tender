<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/tender-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/tender-light.svg">
    <img alt="Tender" src="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/tender-dark.svg" height="48">
  </picture>
</p>

<p align="center">
  <b>Fuel gauge for paid generation (Nano Banana, ElevenLabs, Suno, Meshy) and Prepay API dispenser for Wayland.</b>
</p>

<p align="center">
  <a href="https://github.com/Lamproom/tender/releases/latest"><img src="https://img.shields.io/github/v/release/Lamproom/tender?color=88c0d0&amp;label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/status-early%20(0.7)-ebcb8b" alt="Early, version 0.7">
  <img src="https://img.shields.io/badge/Arch%20%2B%20Hyprland%20first-Linux%20%C2%B7%20Wayland-a3be8c" alt="Arch and Hyprland first; Linux with Wayland">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-b48ead" alt="MIT license"></a>
</p>

<p align="center">
  <img src="docs/assets/hero.svg" width="100%" alt="A dark desktop under a floating Gantry bar of frosted pills. Tender's four fuel tanks show the first tank red and 16:05, when Antigravity's 5-hour image quota comes back, and in a terminal an agent says it will buy the capsule art on Gemini API Prepay instead. A click on the fuel tanks opens the Tender drawer: Antigravity 5h at 0 of about 107 until 16:05, Gemini API Prepay at $13.99 of $100, and ElevenLabs at 87,690 of 122,600 credits, over Lock API, +$25, Billing and Read balances. A click on Lock API locks paid calls: a violet bar crosses the tanks, the drawer says paid API calls are locked and the button becomes Unlock API, and the agent's tender gen is refused with exit 5 before it buys anything. A click outside closes the drawer.">
</p>

<!-- docs -->
<p align="center"><a href="https://lamproom.github.io/tender/"><b>Docs</b></a>: setup, every command and every config key, on one page.</p>
<!-- /docs -->

Tender watches Antigravity's hidden 5-hour Nano Banana image quota from local transcripts, wraps paid Gemini API Prepay image calls behind an image-only model allowlist and `broker` (`NANO_BANANA_API_KEY`), records exact per-call spend from API token metadata, tracks the monthly credits of other generation services and when each refills, and puts a Nord lamp + GTK4 layer-shell drawer in your bar ([Gantry](https://github.com/Lamproom/gantry) or Waybar).

## Features

- **Antigravity 5h fuel watch:** Scans `~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/*/.system_generated/logs/transcript.jsonl` (and `~/.gemini/antigravity/brain`) with an mtime-cached parser to estimate remaining capacity, learn the real 5-hour cap from complete `429 QUOTA_EXHAUSTED` windows (persisted in `state.json`), and capture exact `quotaResetTimeStamp` values on cooldown.
- **Ultra-first & image-only API wrapper (`tender gen`, `tender batch`):** Refuses paid API calls until Antigravity hits an actual `429` cooldown (unless `--allow-paid` is passed), restricts models to `gemini-nano-banana-2.1`, `gemini-3.1-flash-lite-image`, `gemini-3.1-flash-image`, and `gemini-3-pro-image`, and reads only `NANO_BANANA_API_KEY` via `broker exec --request`. `tender batch` submits async Gemini Batch API jobs at 50% off standard pricing on `gemini-nano-banana-2.1` and `gemini-3.1-flash-lite-image`.
- **Exact Prepay & Cloud credit ledger:** Computes dollar cost from `usage` / `usageMetadata` and logs it before the image is decoded or written, so a paid call always shows up. Tracks scheduled `[cloud_credit]` monthly grants and manual `tender cloud-credit` grants in FEFO order (earliest expiry first), burning Cloud credit before Prepay cash while keeping Prepay protected. Every purchase is checked against remaining Cloud credit plus deposit together with calls in flight and batches not collected yet (the money shown as left already has those taken off), and tender stops at the local cap, the kill-switch or an exhausted balance. A call that is killed before its answer arrives is logged at its estimate.
- **Paid images are not thrown away:** An image that can't be written goes to `~/.local/state/tender/recovered/`, an existing file is kept unless you pass `--overwrite`, and a batch stays collectable until every image in it is saved. A submit whose answer got lost is recorded, and `tender batch recover` finds the batch instead of buying it again.
- **Monthly credits (`tender credits`):** Each `[credits.<name>]` table in `config.toml` is a subscription that refills on a day of the month. ElevenLabs and Meshy balances are read from their APIs through `broker` (`ELEVENLABS_API_KEY`, `MESHY_API_KEY`). Suno has no API keys, so tender signs in to it once in your browser (Log in on its card in the drawer, or `tender credits login suno`) and reads it with the others from then on. Any other service is reported with `tender credits set` by whoever just checked. Tender keeps every reading, spots refills (the balance rose), assumes the allowance is back once a reset passes unread, closes a cycle early when credits come back ahead of `reset_day`, flags a refill that is overdue, and suggests a new `reset_day` after two refills on another day. It never edits the config.
- **Agent skill (`skills/tender/SKILL.md`):** Guides coding sessions to exhaust Ultra `image-generator` first, then route paid image jobs through `tender batch` (and single paid fallbacks through `tender gen`).
- **Bar lamp + GTK4 drawer (`tender-board`) + Tier 5 window:** One state at a time in the bar (`idle`, `ok`, `low`, `cooldown`, `api-active` in Nord orange, `api-critical` in Nord red, `critical` / `warn` for spend cap breaches, spikes or imminent renewals <= `renewal_urgent_days`, `credits-wait` when a credit service is empty and refills soon, `credits-out` when one is empty for longer than `credit_long_wait_days`, or with `notify_mode = "full"` `credits-ready` while one has something left and `credits-spent` once all are, plus `locked`, and `error` when its state can't be read). Click opens the anchored `388px` `bar-anchor` drawer (`Overview`, `Resets` and `Ledger`, plus a detail view per credit service); press `o` or click `Full ledger [o]` to open the Tier 5 Spend & Renewal Ledger window (`Overview`, `Subscriptions`, `Renewals`, `API & Credits`) with category burn charts, 12-month renewal spike forecast, optional read-only metered pollers (`cloudflare`, `linode`, `b2`, `github`, `gemini-prepay`), and deduplicated Telegraph alerts (`30d` / `7d` / cap / spike). Middle-click toggles the API kill-switch; right-click opens AI Studio billing.

## Commands

```sh
tender bar                                   # JSON stream for Gantry or Waybar
tender toggle [--center]                     # Toggle GTK4 drawer
tender show [--center]                       # Open the drawer
tender hide                                  # Close it if it is open
tender open [--tab <name>] [--demo]          # Open Tier 5 Spend & Renewal Ledger window
                                             #   tabs: overview, subscriptions, renewals, ledger
tender status [--json]                       # Show 5h bucket + Prepay wallet
tender gen [-p|--prompt] "..." -o out.png    # Paid Gemini API generation via broker
  [--model gemini-nano-banana-2.1] [--ref img.png]... [--aspect 1:1] [--size 1K] [--tag name] [--allow-paid] [--overwrite] [--dry-run]
tender batch submit <manifest.jsonl|->       # Async batch (50% off NB 2.1 / Lite)
  [--model ...] [--size 1K] [--aspect 1:1] [--tag name] [--wait] [--allow-paid] [--overwrite] [--dry-run]
tender batch status [<id>] [--local]         # Poll remote or inspect local batch jobs
tender batch collect [<id>|--all]            # Save images and log discounted costs (default: all)
tender batch cancel <id>...                  # Ask the API to stop batches
tender batch recover [<id>]                  # Find batches whose submit was interrupted
tender batch discard <id> [--force]          # Stop tracking a batch
tender credits [--json]                      # Monthly credit services and their resets
tender credits read [<name>...]              # Read balances from the APIs (asks broker once)
  [--if-granted] [--quiet]                   #   --if-granted: only with a grant already live
tender credits login suno [--no-browser]     # Sign in once so tender can read Suno
tender credits logout suno                   # Forget that sign-in
tender credits set <name> --left N           # Record a balance someone checked
  [--limit N] [--dl-left N] [--dl-limit N] [--next-reset <RFC 3339>] [--plan <name>]
tender credits spend <name> <credits>        # Record credits spent before the next reading
  [--downloads N] [--what <text>] [--tag <label>]
tender credits open <name>                   # Open the service's usage page
tender spend [summary] [--json]              # Subscriptions, renewals, burn & forecast
tender spend read [<key>...] [--if-granted]  # Poll metered services via broker (read-only)
tender spend set <key> --usd <amount>        # Record a manual metered spend reading
tender spend check [--notify] [--json]       # Check budget caps, spikes and renewals (Telegraph)
tender lock | unlock | lock-toggle           # API kill-switch
tender deposit <usd> [--reset-spent]         # Set Prepay deposit (optionally new cycle)
tender topup <usd>                           # Add USD to deposit and clear 402 block
tender cloud-credit [list] [--json]          # Show active Google Cloud / Developer Program credits
tender cloud-credit add <usd>                # Record a Cloud credit grant (--months, --note)
tender cloud-credit set <usd>                # Set active Cloud credit balance (--months, --note)
tender cloud-credit clear                    # Expire active unspent Cloud credits
tender record-spend <usd> --model <id>       # Log an external/manual API call
tender ledger [--limit N] [--all] [--json]   # View recent API calls
tender ledger --repair                       # Drop unreadable lines, keeping the original
tender open-billing                          # Open https://aistudio.google.com/billing
tender doctor [--json]                       # Check config, state, ledger, batches, keys and board
```

Exit codes: `0` done, `1` failed and nothing bought, `2` bad arguments, `3` bought but an image was refused or not saved, `4` outcome unknown (may have been bought), `5` refused by tender, `6` rate limited.

## Credits

```toml
# ~/.config/tender/config.toml
credit_read_every_mins = 15   # `tender bar` reads balances this often, only through a live grant
credit_long_wait_days = 7     # empty for longer than this turns the lamp red

# Optional: pin the Antigravity 5h image cap manually (unset learns it from complete 429 windows).
# antigravity_estimated_cap = 400

# Optional: Google Developer Program monthly Cloud credits that burn before Prepay cash.
# [cloud_credit]
# monthly_usd = 100.0
# reset_day = 20
# reset_time = "00:00"
# reset_tz = "local"
# valid_months = 12
# since = "2026-12-20"        # optional YYYY-MM-DD start date to backfill missed drops

[credits.elevenlabs]          # reader "elevenlabs": read from the API
allowance = 122600
reset_day = 28                # 1-31; a short month uses its last day
reset_time = "00:49"
reset_tz = "utc"              # or "local" (the default)
empty_below = 25              # at or below this counts as empty
url = "https://elevenlabs.io/app/subscription"
costs = [{ label = "one-shot", credits = 11 }, { label = "30 s bed", credits = 330 }]

[credits.suno]                # reader "suno": read with tender's own sign-in
allowance = 10000
downloads = 60
reset_day = 13
alert_on = "downloads"        # "both" (default), "credits" or "downloads": the meter that counts as empty

[credits.meshy]               # reader "meshy"
allowance = 3000
reset_day = 12
```

Where a reset time comes from, in order: the service's API (ElevenLabs reports its next reset), `reset_day`, and, when there is no `reset_day`, the day of the last refill tender saw. `tender bar` never asks broker for a grant: every `credit_read_every_mins` it runs `tender credits read --if-granted`, which reads Suno (when signed in) and only the services whose key already has a live grant (someone just used that service), so no window ever pops up. `r` in the drawer, its Read buttons and `tender credits read` ask once for every key they need.

### Every other key

Each has a default, so leave out what you don't change:

```toml
antigravity_window_hours = 5      # length of Antigravity's image quota window (1-168)
low_threshold_pct = 20            # Antigravity's tank turns amber at or under this share left
antigravity_brain_dirs = []       # more brain/ folders to scan for transcripts, beside the
                                  # ones under ~/.t3 and ~/.gemini that tender finds itself
default_model = "gemini-nano-banana-2.1"   # the model `tender gen` uses without --model
default_deposit_usd = 100.0       # the Prepay deposit the wallet counts down from
max_single_call_usd = 0.50        # refuse any one paid call that would cost more (exit 5)
api_warn_pct = 85                 # the Prepay tank turns red at this share of the deposit spent
api_active_hold_secs = 600        # the lamp shows the API as in use this long after a paid call
billing_url = "https://aistudio.google.com/billing"   # what the drawer's Billing button opens

[bar]
namespace = "waybar"              # the bar's layer-shell namespace, to find its edge
drawer_width = 388                # the drawer's width in pixels (at least 368)

[credits.elevenlabs]
group = "audio"                   # drawer section: audio, 3d, images, video, text or your own
plan = "Creator"                  # plan name shown when the reading doesn't give one
```

### Suno sign-in

Suno hands out no API keys; its API takes an OAuth sign-in instead. Until tender has one, Suno's card has a footer, "Tender can't read Suno yet", with a Log in button (its detail view says the same at more length). Log in (or `tender credits login suno`) registers tender with Suno, opens Suno's approval page in your browser and waits up to ten minutes for you to approve it. While it waits, the footer says when the wait ends ("Approve in your browser by 10:42") and its button becomes Open sign-in, which brings the same page back (handy when it opened in a browser window on another workspace). Tender asks only for `api:v0` (every Suno API call needs it), `profile:read` and `offline_access`: it can read the balance and keep reading it, but never spend credits (that takes `credits:spend`, which tender never asks for). If a read fails, the drawer's notice fades, but `$XDG_RUNTIME_DIR/tender/board.log` keeps the whole error. The token lives in `~/.local/state/tender/suno-auth.json`, readable only by you, and tender renews it as it goes (it isn't kept in broker because every renewal replaces it). If Suno stops accepting it, tender deletes it and the card asks you to log in again. `tender credits logout suno` revokes and deletes it. To keep reporting Suno by hand instead, set `reader = "manual"`.

## Lamp modes

`notify_mode` picks what the lamp is for. Either way, paid API trouble (`api-active`, `api-critical`) and `error` still take the lamp first.

```toml
notify_mode = "full"              # "empty" (the default) or "full"
notify_exclude = ["antigravity"]  # services the lamp leaves out; the drawer still shows them
```

**`empty`** warns when something runs out. Each empty service is listed with how long until it refills, the longest wait first. The lamp is red while one waits longer than `credit_long_wait_days`, and yellow when all of them refill sooner.

The pictures here are the lamp in Waybar.

![Lamp in empty mode: EL 19d · SU 5d · ME 4d in red](docs/img/lamp-empty.png)

**`full`** nudges you to use monthly credits before they reset. While every watched service is spent or on cooldown the lamp is the dim spark alone. Once one has something left, the spark gives way to a green pill, styled like the paid API one, listing what is left of each allowance (`SU 41/60`, the way the API pill shows `$16/$100`), the one that refills soonest first. A `~` in front marks a balance that is old, assumed after a reset, or no longer readable. The tooltip says when each refills.

![Lamp in full mode with everything spent: the dim spark](docs/img/lamp-spent.png)

![Lamp in full mode with credits left: ME 2.1k/3k · SU 41/60 in a green pill](docs/img/lamp-ready.png)

The drawer gives each ready service a green line:

<img src="docs/img/drawer-full.png" alt="Drawer in full mode" width="412">

What counts as empty, in both modes, is `empty_below` on credits and a download count of 0, narrowed per service by `alert_on`. Suno's song credits always outlast its 60 downloads, so `alert_on = "downloads"` makes the lamp count its downloads (`SU 41/60` is 41 of 60 downloads left). `notify_exclude` takes `antigravity` or any `[credits.<key>]` key. Antigravity's 5-hour window rolls over all day, so in full mode it would keep the lamp green nonstop; leave it out unless you want that.

## Drawer

The drawer looks like every other bar-anchor drawer (Switchyard's palette and a monospace font), whatever Waybar's colors and font are. To restyle it, put GTK CSS in `~/.config/bar-anchor/style.css` for every drawer or in `~/.config/tender/style.css` for this one; edits apply to an open drawer as you save, and redefining an `@ba_` color there (`@define-color ba_accent #81a1c1;`) recolors everything that uses it. Its font can also come from `config.toml`:

```toml
[theme_sync]
font = "Iosevka"   # unset keeps the shared drawer font
```

## Spend and renewals

Add `[budget]` and `[subscriptions.<key>]` entries (plus optional `subscriptions_files` for private household bills kept outside shared dot-files) to track recurring subscriptions, annual renewals, and metered cloud spend in the Tier 5 Spend & Renewal Ledger window (`tender open`, or `o` in the drawer).

```toml
[budget]
monthly_cap_usd = 0.0          # total monthly spend cap in USD (0 disables)
spike_pct = 135                # alert when metered spend hits this % of baseline (0 disables)
renewal_warn_days = 30         # normal Telegraph notice window for renewals
renewal_urgent_days = 7        # urgent Telegraph notice and lamp window
telegraph_alerts = true        # send deduplicated alerts via notify-send (Telegraph)
spend_read_every_mins = 60     # background --if-granted poll interval (0 disables)

# subscriptions_files = ["~/.config/tender/subscriptions.toml"]

[subscriptions.cloudflare]
name = "Cloudflare"            # optional display name
category = "cloud"             # grouping category (defaults to "other")
amount_usd = 5.0               # recurring price per cadence, or baseline for metered
cadence = "monthly"            # monthly, quarterly, annual, or metered
# renew_date = "2027-06-15"    # explicit next renewal date (YYYY-MM-DD)
# renew_day = 15               # day of month (1-31) when renew_date is unset
auto_renew = true              # whether the subscription renews automatically
# monthly_cap_usd = 10.0       # optional per-service cap (0 flags spend above $0)
# orgs = ["MyOrg"]             # GitHub orgs to poll when poller = "github"
alert_on_usage = false         # alert on any non-zero metered usage this month
poller = "cloudflare"          # manual, cloudflare, linode, b2, github, or gemini-prepay
url = "https://dash.cloudflare.com/"
# note = "Workers Paid plan"   # optional note shown in the ledger
```

- `monthly_cap_usd = 0.0` is supported on `[subscriptions.<key>]` to alert on any spend above `$0`.
- `alert_on_usage = true` emits a Telegraph and lamp warning whenever non-zero metered or private usage is recorded for the current month.
- `orgs = ["MyOrg"]` polls GitHub organization billing and private repository compute alongside the authenticated user when `poller = "github"`.
- For `poller = "cloudflare"`, Tender uses `CLOUDFLARE_BILLING_TOKEN` if present in `broker`, falling back to `CLOUDFLARE_API_TOKEN` (requiring `Billing Read` and `Account Analytics Read` for spend policies and GraphQL meter overage).
- For `poller = "b2"`, Tender handles bucket-scoped keys and paginates `b2_list_file_versions` to estimate storage cost; background `--if-granted` polls run at most once per 24 hours.

Its keys are the ones every drawer shares: `1`-`3`, Tab and Shift+Tab switch tabs, and Esc steps back out of a service's detail view, then closes the drawer. Tender's own: `r` reads balances (only the open service's in its detail view), `l` locks or unlocks paid API calls, `o` opens the Tier 5 Spend & Renewal Ledger window, `b` opens billing, Backspace leaves a detail view. Letters never act with Ctrl, Alt or Super held, or again while held down.

## Install

**On Arch**, add [Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds#install) to your paru config once, then:

```sh
paru -Sy --pkgbuilds && paru -S lamproom-tender-bin
tender doctor
```

Linux binaries for x86_64 are on the [releases page](https://github.com/Lamproom/tender/releases). They need `gtk4` and `gtk4-layer-shell` for the drawer. To build it yourself (including on aarch64):

```sh
sudo pacman -S --needed gtk4 gtk4-layer-shell
cargo build --workspace --release --locked
install -Dm755 target/release/tender target/release/tender-board -t ~/.local/bin/
```

## Gantry

[Gantry](https://github.com/Lamproom/gantry) draws tender as fuel tanks, one per service, at the level of the meter that decides when it counts as empty. Each line of `tender bar` carries them as `tanks` (`label`, `fill` from 0 to 1, and `status`: `ok`, `low`, `out`, `stale` or `unknown`), and `locked` for the API kill switch.

## Waybar

```jsonc
"custom/tender": {
  "exec": "tender bar",
  "restart-interval": 5,
  "return-type": "json",
  "on-click": "tender toggle",
  "on-click-middle": "tender lock-toggle",
  "on-click-right": "tender open-billing",
  "tooltip": true
}
```

The lamp sets one class at a time on `#custom-tender`. For the two full-mode states, in Nord:

```css
#custom-tender.credits-ready {
  color: #a3be8c;
  background: rgba(163, 190, 140, 0.18);
  border: 1px solid rgba(163, 190, 140, 0.58);
  font-weight: 700;
}
#custom-tender.credits-spent { color: #616e88; }
```
