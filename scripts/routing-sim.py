#!/usr/bin/env python3
"""Compare account-routing policies on scripted quota scenarios.

One unit is 1% of a 1x plan's weekly window, so a 20x plan holds 2000 units a
week and a 5x seat 500. Time advances in 15-minute ticks. Each tick the policy
names one account for the whole demand of that tick.

Reported per policy: demand served, demand left unmet (every account at a
wall), weekly room lost at resets, reset-grant value captured, and switches.
Run: python3 scripts/routing-sim.py [--scenario NAME] [--json]
"""
import argparse
import json
import math
from dataclasses import dataclass, field

TICK = 0.25
WEEK = 168.0
FIVE = 5.0
SWEEP_BEFORE_EXPIRY = 1 / 6


@dataclass
class Account:
    name: str
    mult: float
    priority: int
    week_used_pct: float = 0.0
    week_reset_in: float = WEEK
    five_share: float = 0.125
    grants: list = field(default_factory=list)
    five_used: float = 0.0
    five_reset_in: float = FIVE
    lost: float = 0.0
    grant_value: float = 0.0

    def __post_init__(self):
        self.week_cap = self.mult * 100.0
        self.five_cap = self.week_cap * self.five_share
        self.week_used = self.week_cap * self.week_used_pct / 100.0
        self.grants = sorted(self.grants)

    def room(self):
        return max(0.0, min(self.week_cap - self.week_used, self.five_cap - self.five_used))

    def week_room(self):
        return max(0.0, self.week_cap - self.week_used)

    def deadline(self):
        """Hours until the weekly room stops being worth anything."""
        return min([self.week_reset_in] + self.grants[:1])

    def throughput(self, hours):
        """Most the 5-hour window lets this account take in `hours`."""
        first = min(hours, self.five_reset_in)
        rest = max(0.0, hours - first)
        return (self.five_cap - self.five_used) + self.five_cap * math.ceil(rest / FIVE - 1e-9)

    def redeem(self):
        self.grants.pop(0)
        self.grant_value += self.week_used
        self.week_used = 0.0
        self.five_used = 0.0

    def advance(self):
        self.week_reset_in -= TICK
        self.five_reset_in -= TICK
        self.grants = [g - TICK for g in self.grants]
        if self.grants and self.grants[0] <= SWEEP_BEFORE_EXPIRY:
            if self.week_used > 0:
                self.redeem()
            else:
                self.grants.pop(0)
        if self.five_reset_in <= 0:
            self.five_used, self.five_reset_in = 0.0, FIVE
        if self.week_reset_in <= 0:
            self.lost += self.week_room()
            self.week_used, self.week_reset_in = 0.0, WEEK
        if self.week_room() <= 0 and self.grants:
            self.redeem()


def workdays(rate, start=10, end=24, weekend=0.3):
    def demand(hour):
        day, clock = int(hour // 24) % 7, hour % 24
        if not start <= clock < end:
            return 0.0
        return rate * (weekend if day >= 5 else 1.0)

    return demand


def mean_rate(demand):
    return sum(demand(i * TICK) for i in range(int(WEEK / TICK))) / (WEEK / TICK)


# Policies. Each returns the account to use, or None when nothing has room.


def by_priority(accounts, **_):
    ready = [a for a in accounts if a.room() > 0]
    return min(ready, key=lambda a: a.priority, default=None)


def percent_pace(accounts, **_):
    """The shipped rule: an account behind pace on every window goes first."""
    ready = [a for a in accounts if a.room() > 0]

    def key(a):
        week_behind = a.week_used / a.week_cap < 1 - a.week_reset_in / WEEK
        five_behind = a.five_used / a.five_cap < 1 - a.five_reset_in / FIVE
        wasting = [g for g in a.grants if g < a.week_reset_in + WEEK]
        lost = [min(a.week_reset_in, a.five_reset_in)] if week_behind and five_behind else []
        lost += wasting[:1]
        return ((0, min(lost)) if lost else (1, 0), a.priority)

    return min(ready, key=key, default=None)


def earliest_deadline(accounts, **_):
    ready = [a for a in accounts if a.room() > 0]
    return min(ready, key=lambda a: (a.deadline(), a.priority), default=None)


LEAVE_SHARE = 0.7


def use_or_lose(accounts, forecast, current=None, **_):
    """Priority order, unless an account's room outlasts all it could take.

    An account is use-or-lose when its weekly room is at least what demand and
    its 5-hour window let it absorb before its deadline (reset, or the expiry
    of a reset grant that would otherwise refill less than a full window).
    Such room is free: spending it costs nothing later. Earliest deadline wins.
    The account in use stays use-or-lose until its room falls to LEAVE_SHARE of
    that amount, so spending it does not bounce the session straight back.
    """
    ready = [a for a in accounts if a.room() > 0]
    urgent = []
    for a in ready:
        hours = a.deadline()
        absorb = min(forecast * hours, a.throughput(hours))
        share = LEAVE_SHARE if a.name == current else 1.0
        if a.week_room() >= absorb * share:
            urgent.append(a)
    if urgent:
        return min(urgent, key=lambda a: (a.deadline(), a.priority))
    return min(ready, key=lambda a: a.priority, default=None)


POLICIES = {
    "priority": by_priority,
    "shipped": percent_pace,
    "deadline": earliest_deadline,
    "use-or-lose": use_or_lose,
}


def scenarios():
    team = dict(name="team5x", mult=5, priority=0)
    own = dict(name="own20x", mult=20, priority=1)
    return {
        "U1 steady, team first, no grants": (
            [dict(team, week_reset_in=120), dict(own, week_reset_in=60)],
            workdays(6),
        ),
        "U2 team grant expires in 60h": (
            [dict(team, week_used_pct=77, week_reset_in=120, grants=[60, 300]), dict(own, week_reset_in=150)],
            workdays(6),
        ),
        "U3 own20x 60% left, resets in 8h": (
            [dict(team, week_reset_in=150), dict(own, week_used_pct=40, week_reset_in=8)],
            workdays(6, start=0),
        ),
        "U4 both resetting soon": (
            [dict(team, week_used_pct=30, week_reset_in=20), dict(own, week_used_pct=50, week_reset_in=10)],
            workdays(6, start=0),
        ),
        "U5 demand above all capacity": (
            [dict(team, week_reset_in=120, grants=[90]), dict(own, week_reset_in=60, grants=[200])],
            workdays(40, start=0, weekend=1.0),
        ),
        "U6 heavy week, grant on the low priority": (
            [dict(team, week_reset_in=100), dict(own, week_used_pct=60, week_reset_in=140, grants=[48])],
            workdays(22),
        ),
        "U7 light use": (
            [dict(team, week_reset_in=120), dict(own, week_reset_in=60)],
            workdays(1.5),
        ),
        "U8 personal first, team grant in 72h": (
            [dict(team, priority=1, week_used_pct=20, week_reset_in=130, grants=[72]), dict(own, priority=0, week_reset_in=100)],
            workdays(12),
        ),
    }


def run(policy, spec, demand, hours=2 * WEEK):
    accounts = [Account(**a) for a in spec]
    forecast = mean_rate(demand)
    served = unmet = 0.0
    switches, current = 0, None
    for step in range(int(hours / TICK)):
        want = demand(step * TICK) * TICK
        while want > 1e-9:
            account = policy(accounts, forecast=forecast, current=current)
            if account is None:
                unmet += want
                break
            if current is not None and account.name != current:
                switches += 1
            current = account.name
            take = min(want, account.room())
            account.week_used += take
            account.five_used += take
            served += take
            want -= take
            if account.week_room() <= 0 and account.grants:
                account.redeem()
        for account in accounts:
            account.advance()
    return {
        "served": round(served),
        "unmet": round(unmet),
        "lost": round(sum(a.lost for a in accounts)),
        "grants": round(sum(a.grant_value for a in accounts)),
        "switches": switches,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--scenario", help="substring of a scenario name")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    out = {}
    for name, (spec, demand) in scenarios().items():
        if args.scenario and args.scenario not in name:
            continue
        out[name] = {label: run(policy, spec, demand) for label, policy in POLICIES.items()}
    if args.json:
        print(json.dumps(out, indent=1))
        return
    for name, rows in out.items():
        print(f"\n{name}")
        print(f"  {'policy':<12}{'served':>8}{'unmet':>8}{'lost':>8}{'grants':>8}{'switch':>8}")
        for label, r in rows.items():
            print(f"  {label:<12}{r['served']:>8}{r['unmet']:>8}{r['lost']:>8}{r['grants']:>8}{r['switches']:>8}")


if __name__ == "__main__":
    main()
