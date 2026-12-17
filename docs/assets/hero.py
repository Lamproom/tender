#!/usr/bin/env python3
"""Writes docs/assets/hero.svg: the README's animated hero.

A 12.5 second loop on the suite's desk, the same Tuesday afternoon every
Lamproom hero shows, under the real waybar. Antigravity's 5h image quota
runs out and Tender's spark shows when it comes back; in a terminal an
agent says it will buy the art on Gemini API Prepay instead. A click opens
the drawer out of the spark: the 5h bucket on reset, the Prepay meter and
ElevenLabs' monthly credits, over Lock API. A click on Lock API locks paid
calls (the spark says LOCK, the drawer says so and offers Unlock API), and
the agent's `tender gen` is refused before it buys anything. A click
outside closes the drawer.

The bar, the drawer's look and the desk come from dot-files' herokit
(docs/bar/herokit, beside this checkout; DOT_FILES=<dir> points elsewhere):
the bar is drawn from the real waybar config, the drawer's sizes and colors
from bar-anchor's look.css and palette.rs and from this repo's
crates/tender-board/src/style.css. The drawer below is built widget for
widget the way crates/tender-board/src/drawer.rs and credits_ui.rs build
it, so the hero and the drawer change together. dot-files' desktop tour
runs the part above the panel mark to show this drawer in its own hero.

Pure CSS animation inside the SVG, so GitHub plays it in an <img>. With
reduced motion it is a still of the locked drawer and the refused call.

    python3 docs/assets/hero.py
"""

import os
import sys
from dataclasses import dataclass, replace
from pathlib import Path

sys.dont_write_bytecode = True  # leave no __pycache__ in dot-files
if "herokit" not in sys.modules:  # dot-files' build.py has it loaded already
    sys.path.insert(0, os.path.join(os.environ.get("DOT_FILES", os.path.expanduser("~/Sites/dot-files")), "docs/bar"))
import herokit as kit  # noqa: E402
from herokit.ui import text_width  # noqa: E402

APP = Path(__file__).resolve().parents[2]

# ---------------------------------------------------------------- the drawer
# crates/tender-board/src/drawer.rs and credits_ui.rs, widget for widget.
# The look is bar-anchor's with Tender's own stylesheet on top, as the
# drawer loads it.

LOOK = kit.Look(app_css=APP / "crates/tender-board/src/style.css")
DRAWER_W = 388  # config.rs drawer_width
SPARK = "\U000f0ae2"  # lamp.rs SPARK: the header's lamp is the bar's spark
DOT = "\u00b7"

# The desk's moment: Tue Nov 10, 14:32. Antigravity's 5h window hit its 429
# and comes back at 16:05; the Prepay cycle holds 342 calls ($13.99). Made-up
# numbers, in the formats drawer.rs prints them; the layout is what
# `tender-board --shot` drew for a scratch install holding the same state
# (dot-files' docs/bar/README.md, "Checking a hero against its drawer").
AGY_USED, AGY_CAP, AGY_RESET, AGY_WAIT = 107, 107, "16:05", "1h 33m"
DEPOSIT = 100.0
MODEL, MODEL_SHORT = "gemini-nano-banana-2.1", "NB 2.1"
EST_STD, EST_BATCH = 0.041, 0.020  # models.rs est_1k_std_usd / est_1k_batch_usd
CALL = 0.0408  # one 1K NB 2.1 image: 294 input and 1,290 image tokens


@dataclass(frozen=True)
class Service:
    """A monthly credit service's card (credits_ui::service_card)."""
    name: str
    abbr: str
    group: str
    left: int
    limit: int
    status: str  # credits_ui::status_text
    reset: str  # credits_ui::reset_text
    since: str  # credits_ui::cycle_use


# ElevenLabs read from its API minutes ago: 87,690 of 122,600 left, 11 a
# one-shot (config.toml costs), refilling on the 28th.
ELEVENLABS = Service("ElevenLabs", "EL", "AUDIO", 87_690, 122_600, "\u2248 7,971 \u00d7 one-shot",
                     "Resets Nov 28 00:00 (17d)", "since Oct 28")


@dataclass(frozen=True)
class Desk:
    """What the drawer shows: the lamp's class (Lamp::build), the header's
    chip, the tab, the wallet and the credit services."""
    lamp: str
    chip: str
    tab: str = "Overview"
    spent: float = 13.9938
    calls: int = 342
    active: bool = False  # a paid call within api_active_hold_secs
    locked: bool = False
    services: tuple = (ELEVENLABS,)
    ledger: tuple = ()  # (day, time, tag, cost), newest first


# On reset with no paid call running (the hero), and one paid call later
# (dot-files' tour, which locks while it runs).
COOLDOWN = Desk("cooldown", "ON RESET")
ACTIVE = Desk("api-active", "PAID API ACTIVE", spent=13.9938 + CALL, calls=343, active=True)
LOCKED = replace(ACTIVE, chip="API LOCKED", locked=True)
# The hero locks before anything is bought: the lamp stays on reset.
HELD = replace(COOLDOWN, chip="API LOCKED", locked=True)
# The ledger's twelve newest rows (drawer.rs LEDGER_ROWS), as dot-files'
# tour shows it just after Lock API, with the quota on reset and nothing
# bought today: yesterday's afternoon on reset (a batch of tiles at half
# price, portraits).
LEDGER = replace(HELD, tab="Ledger", ledger=(
    *(("YESTERDAY", f"17:{52 - 3 * i:02d}", "harbor-tiles", 0.0204) for i in range(7)),
    ("YESTERDAY", "16:58", "npc-portraits", 0.0810),
    *(("YESTERDAY", f"16:{41 - 6 * i:02d}", "npc-portraits", CALL) for i in range(4)),
))


def status_of(lamp: str) -> str:
    """drawer.rs status_of: the shared state color for a lamp class."""
    return {"ok": "frost", "credits-ready": "go", "low": "caution", "cooldown": "caution", "credits-wait": "caution",
            "api-active": "caution", "error": "stop", "api-critical": "stop", "credits-out": "stop",
            "locked": "violet"}.get(lamp, "idle")


def header(d: Desk) -> kit.Box:
    """widgets::Header with Tender's spark in the lamp (Board::new)."""
    st = status_of(d.lamp)
    sub = f"Generation fuel {DOT} {len(d.services) + 1} services" if d.services else f"NB2 included + {MODEL_SHORT} Prepay"
    who = kit.VBox([kit.Label("TENDER", "brand"), kit.Label(sub, "sub", ellipsize=True)], 0, hexpand=True,
                   valign="center")
    return kit.HBox([kit.Label(SPARK, ["lamp", st], valign="center"), who, kit.chip(d.chip, st)], 10, "header")


def wrapped(text: str, cls) -> kit.Label:
    return kit.Label(text, cls, wrap=True)


def split(left: str, right: str) -> kit.Box:
    """A small dim line with a second one pushed to the right."""
    return kit.HBox([kit.Label(left, "small dim", hexpand=True), kit.Label(right, "small dim")], 6)


def banners(d: Desk) -> list:
    """Board::render_banners: the lock, then the paid API line."""
    out = []
    if d.locked:
        out.append(wrapped("Paid API calls are LOCKED by tender. Middle-click Waybar or click Unlock API to allow "
                           "`tender gen`.", "banner"))
    if d.active:
        out.append(wrapped(f"Paid Gemini API active ({MODEL}): ${d.spent:.2f} of ${DEPOSIT:.2f} Prepay spent.",
                           "banner caution"))
    return out


def overview(d: Desk) -> list:
    """Board::render_overview: banners, the 5h bucket, Prepay, then a card
    per credit service under its group."""
    body = banners(d)
    if d.services:
        body.append(kit.section(f"IMAGES {DOT} NANO BANANA"))
    body.append(kit.tile([
        kit.HBox([kit.Label("Antigravity 5h (NB2 included)", "meter-title", hexpand=True),
                  kit.Label(f"0 / ~{AGY_CAP} left", "meter-val caution")], 6),
        kit.Meter(0.0, status="caution", valign="center"),
        split(f"{AGY_USED} used {DOT} 429 QUOTA_EXHAUSTED", f"Resets {AGY_RESET} ({AGY_WAIT})"),
    ]))
    left = DEPOSIT - d.spent
    pct = d.spent / DEPOSIT * 100
    tone = "caution" if d.active else "frost"
    body.append(kit.tile([
        kit.HBox([kit.Label(f"Gemini API Prepay ({MODEL_SHORT})", "meter-title", hexpand=True),
                  kit.Label(f"${d.spent:.2f} / ${DEPOSIT:.0f}", f"meter-val {tone}")], 6),
        kit.Meter(pct / 100, status=tone, valign="center"),
        split(f"{pct:.0f}% used (${left:.2f} left)", f"~{int(left / EST_STD)} std / ~{int(left / EST_BATCH)} batch"),
    ]))
    group = ""
    for s in d.services:
        if s.group != group:
            group = s.group
            body.append(kit.section(group))
        body.append(kit.tile([
            kit.HBox([kit.Label(s.name, "meter-title", ellipsize=True), kit.badge("LIVE", "frost"), kit.Space(),
                      kit.Label(f"{s.left:,} / {s.limit:,}", "meter-val frost"),
                      kit.Button("Details \u203a", "flat-chip", valign="center", spot=f"details:{s.abbr.lower()}")], 6),
            kit.Meter(s.left / s.limit, status="frost", valign="center"),
            kit.HBox([kit.Label(s.status, "small dim", hexpand=True, ellipsize=True), kit.Label(s.reset, "small dim")],
                     6),
        ], status="still"))
    return body


def ledger(d: Desk) -> list:
    """Board::render_ledger: the filter chips, the cycle in each service's
    own unit (a grid), then the rows by day and the note on credit rows."""
    chips = kit.HBox([kit.Button(t, ["flat-chip"] + (["active"] if i == 0 else []), spot=f"filter:{i}")
                      for i, t in enumerate(["All", "Nano Banana", *(s.name for s in d.services)])], 4)
    cells = [("NB", f"Prepay, {d.calls} calls", f"${d.spent:.2f}")]
    cells += [(s.abbr, s.since, f"{s.limit - s.left:,} cr") for s in d.services]
    amount_w = max(text_width(c[2], 12, True) for c in cells)  # the grid's third column
    grid = kit.VBox([kit.HBox([kit.Label(a, "abbr"), kit.Label(w, "small", hexpand=True),
                               kit.Label(m, "meter-val", size=(amount_w, -1))], 8) for a, w, m in cells], 5)
    body = [chips, kit.tile([kit.section("THIS CYCLE, IN EACH SERVICE'S OWN UNIT"), grid], 4)]
    day, rows = "", []
    for when, hhmm, tag, cost in d.ledger:
        if when != day:
            if rows:
                body.append(kit.VBox(rows, 5))
                rows = []
            body.append(kit.section(when))
            day = when
        rows.append(kit.HBox([kit.Label("NB", "abbr", valign="center"),
                              kit.Label(f"{hhmm} {DOT} {MODEL_SHORT} {DOT} {tag}", "small", hexpand=True, ellipsize=True),
                              kit.Label(f"${cost:.4f}", "meter-val frost")], 8, "ledger-row well"))
    body.append(kit.VBox(rows, 5))
    body.append(wrapped("Credit rows are written by whoever spent them, with `tender credits spend`.", "small dim"))
    return body


def panel(d: Desk) -> kit.Drawn:
    """Board::new's column: header, (the notice, empty), tabs, the scrolled
    body (the tab's content, then the actions on Overview) and the footer."""
    content = overview(d) if d.tab == "Overview" else ledger(d)
    body = [kit.VBox(content, 10)]
    if d.tab == "Overview":
        lock = kit.Button("Unlock API" if d.locked else "Lock API",
                          "violet" if d.locked else "caution" if d.active else "", hexpand=True, spot="action:lock")
        body.append(kit.actions([lock] + [kit.Button(t, hexpand=True, spot=f"action:{k}") for k, t in
                                          (("topup", "+$25"), ("billing", "Billing"), ("read", "Read balances"))]))
    footer = kit.footer([("1-3", "tabs"), ("r", "read balances"), ("l", "lock"), ("Esc", "close")])
    return kit.Panel(LOOK, "tender", DRAWER_W, [header(d), kit.tabs(["Overview", "Resets", "Ledger"], d.tab),
                                                 kit.VBox(body, 10), footer], spacing=10).draw()


# Each look by name, for `preview.py --panel tender api` in dot-files.
LOOKS = {"cooldown": COOLDOWN, "held": HELD, "api": ACTIVE, "locked": LOCKED, "ledger": LEDGER}
PANELS = {name: (lambda d=d: panel(d)) for name, d in LOOKS.items()}


def draw_drawer(state="api"):
    """One look of the drawer, for dot-files' tour: (svg, height, spots),
    spots as (x, y, w, h) in the drawer's own coordinates: tab:<name>,
    action:lock (and the other buttons), details:el, filter:<i>. The looks
    are "cooldown" (Antigravity on reset), "held" (that, locked), "api"
    (a paid call running), "locked" (that, locked) and "ledger"."""
    p = panel(LOOKS[state])
    return p.svg, p.h, p.spots


def center(spot):
    x, y, w, h = spot
    return x + w / 2, y + h / 2


# ---- end of the panel ----
# dot-files' bar hero (docs/bar/apps.py) runs everything above this line
# to draw the panel in its own tour, so keep the panel's code above it and
# the story below it.

from svgkit import DIM, FG, FROST, STOP, Svg, at, visible_points  # noqa: E402

T = 12.5  # loop seconds
RESET_SEEN = 0.5  # Antigravity's 429 lands: the spark shows the reset
SAYS = 0.9  # the agent says what it will do
CLICK_LAMP, OPEN = 2.4, 2.48
CLICK_LOCK = 4.4
LAG = 0.1  # `tender lock-toggle` runs, and the bar and the drawer read it
GEN, REFUSED = 5.6, 6.3
CLICK_OUT = 9.8
RESET = 11.8
STILL = 7.4  # reduced motion: the drawer locked, the call refused

# The README's alt text says the same.
ALT = (
    "A dark desktop under a floating waybar of frosted pills. Tender's spark turns amber and shows 16:05, when "
    "Antigravity's 5-hour image quota comes back, and in a terminal an agent says it will buy the capsule art on "
    "Gemini API Prepay instead. A click on the spark opens the Tender drawer: Antigravity 5h at 0 of about 107 "
    "until 16:05, Gemini API Prepay at $13.99 of $100, and ElevenLabs at 87,690 of 122,600 credits, over Lock "
    "API, +$25, Billing and Read balances. A click on Lock API locks paid calls: the spark adds LOCK, the drawer "
    "says paid API calls are locked and the button becomes Unlock API, and the agent's tender gen is refused "
    "with exit 5 before it buys anything. A click outside closes the drawer."
)

hero = kit.Hero(T, STILL, ALT, changes={
    # The bar names the focused window: the agent's terminal.
    "hyprland/window": [(0.0, "storefront")],
    "custom/tender": [(RESET_SEEN, "on-reset"), (CLICK_LOCK + LAG, "on-reset-locked"), (RESET, "idle")],
})
# The camera: the terminal, the drawer above the lamps and the right of the
# bar, a faithful crop of the 1920x1080 desk. Its edges fall between pills
# in every state of the spark (a wider spark pushes the lamps and Tannoy
# left): after the window title and before Tannoy's cover on the left,
# between Timetable and Steam on the right.
VIEW_X = 612
hero.view(kit.View(VIEW_X, 1080 - kit.CANVAS_H, kit.CANVAS_W))

# The terminal the agent works in, left of the drawer.
TX, TY, TW, TH = VIEW_X + 14, 610, 414, 340
SIZE = 12.5
COLS = int((TW - 36) / (SIZE * 0.6))  # JetBrains Mono's advance is 0.6 em
LINE = 19
hero.window(TX, TY, TW, TH, "kitty \u00b7 claude \u00b7 ~/Sites/storefront")
svg: Svg = hero.svg


def term(y, s, color=FG, spans=None):
    """A terminal line, shown during `spans` (always, without)."""
    if spans:
        name = svg.keyframes("opacity", visible_points(spans, fade=0.05, loop=T))
        svg.add(f'<g class="a" style="animation-name:{name}" opacity="{1 if at(spans, STILL) else 0}">')
    svg.text(TX + 18, y, s, SIZE, color)
    if spans:
        svg.add("</g>")


def block(y, lines, color, spans, soft=False):
    """Lines from one moment on; `soft` wraps a program's long line at the
    terminal's last column, as kitty does."""
    if soft:
        lines = [ln[i:i + COLS] for ln in lines for i in range(0, len(ln), COLS)]
    for i, s in enumerate(lines):
        assert len(s) <= COLS, (len(s), COLS, s)
        term(y + i * LINE, s, color, spans)
    return y + len(lines) * LINE


y = TY + 66
y = block(y, ["\u25cf Antigravity's image quota is on reset until",
              "  16:05, so I'll buy the capsule art on Prepay",
              "  with tender gen, about $0.04 an image."], DIM, [(SAYS, RESET)]) + 10
y = block(y, ["$ tender gen --tag capsule -o capsule.png \\",
              '    -p "a lantern over a frozen harbor, key art"'], FROST, [(GEN, RESET)])
# guard.rs's refusal, as main.rs prints it.
y = block(y, ["error: API is locked by tender. Stop and ask the owner to unlock it (Waybar "
              "middle-click, or Unlock API in the drawer)."], STOP, [(REFUSED, RESET)], soft=True) + 10
block(y, ["\u25cf Tender refused it (exit 5) and nothing was",
          "  bought. I'll wait for 16:05 and use the",
          "  included quota."], DIM, [(REFUSED + 0.5, RESET)])

# The drawer: open on the reset, locked after the click.
opened, held = panel(COOLDOWN), panel(HELD)
drawer = hero.panel("custom/tender", [(0.0, opened), (CLICK_LOCK + LAG, held)], OPEN, CLICK_OUT + 0.05)
hero.click(CLICK_LAMP, "custom/tender")
hero.click(CLICK_LOCK, drawer.point("action:lock", CLICK_LOCK))
hero.press(drawer, "action:lock", CLICK_LOCK)
hero.click(CLICK_OUT, (VIEW_X + 330, 480))
hero.rest = hero.to_canvas((TX + TW - 70, TY + TH - 40), 0)

out = hero.render()
Path(__file__).with_name("hero.svg").write_text(out, encoding="utf-8")
print(f"wrote hero.svg ({len(out) // 1024} KB); drawer {DRAWER_W}x{opened.h:.0f}/{held.h:.0f} "
      f"at ({drawer.x:.0f}, {drawer.bottom - held.h:.0f}); terminal {COLS} columns")
