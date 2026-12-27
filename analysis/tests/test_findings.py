"""The figures of ``docs/quant.md`` against the result files they come from."""

from __future__ import annotations

import json
import re
from functools import lru_cache
from pathlib import Path

import pytest

DOCS = Path(__file__).resolve().parents[2] / "docs"
PAGE = (DOCS / "quant.md").read_text(encoding="utf-8")


@lru_cache
def load(name: str) -> dict:
    return json.loads((DOCS / "evidence" / f"{name}.json").read_text(encoding="utf-8"))


def value(name: str, path: str):
    x = load(name)
    for key in path.split("/"):
        x = x[int(key)] if isinstance(x, list) else x[key]
    return x


def shown(x: float, form: str) -> str:
    """The page writes a real minus sign."""
    return format(x, form).replace("-", "\u2212")


def interval(name: str, path: str, form: str, sign: float = 1.0) -> str:
    low, high = sorted(sign * v for v in value(name, path))
    return f"[{shown(low, form)}, {shown(high, form)}]"


def row(start: str) -> str:
    """The one table row or list item that starts with these words, on one line."""
    items = re.split(r"\n(?=[|\-#\n])", PAGE)
    found = [i for i in items if i.lstrip("|- ").startswith(start)]
    assert len(found) == 1, (start, len(found))
    return " ".join(found[0].split())


def replay(rule: str, latency: float, key: str) -> float:
    rows = load("exchange-latency")["replay"]["rows"]
    (found,) = [r for r in rows if r["rule"] == rule and r["latency_ms"] == latency]
    return found[key]


def lag() -> dict:
    """How far Bybit is ahead of OKX, in ms by the exchanges' own clocks."""
    return load("price-discovery")["pairs"]["bybit/okex-swap"]["exchange"]["lag_ms"]


def schedule(name: str) -> dict:
    """The main setting: test days, a tenth of the median half hour, posted orders."""
    (found,) = [
        s
        for s in load("execution")["schedules"]
        if (s["days"], s["schedule"], s["child"], s["size"]) == ("test", name, "post", "10%")
    ]
    return found


HAR = "losses/qlike/comparisons/har - last/day"
LATENCY = "tests/replay: adverse selection per unit traded (bp), 10 ms against 0"
QUOTING = "test/{} proportional 10000us fee 0/mean/equity_at_last_mid"
ORDERS = "variants/main/statistics"
FULL, NONE = "weights_less_full_depth", "weights_less_no_depth"


def estimate(name: str, path: str, form: str, centre: str, ends: str, sign: float = 1.0) -> str:
    """A value with its interval, as the page writes the two."""
    return (
        f"{shown(sign * value(name, f'{path}/{centre}'), form)} "
        f"{interval(name, f'{path}/{ends}', form, sign)}"
    )


CLAIMS = {
    "Does order-flow imbalance": lambda: [
        shown(value("microstructure", "impact_1s/a1_ofi/r2_train"), ".3f"),
        estimate("microstructure", "impact_1s/a1_ofi", ".3f", "r2_oos", "r2_oos_ci"),
    ],
    "Does the size of the best quotes": lambda: [
        estimate(
            "microstructure", "imbalance_next_move", ".3f", "test_auc", "test_auc_ci_200_resamples"
        ),
    ],
    "How far do market orders": lambda: [
        f"{100 * reach['observed'][0] / sum(reach['observed']):.1f} % stop"
        for reach in [value("microstructure", "fill_intensity/exclude_negative/gof_train")]
    ]
    + [
        f"{100 * value('microstructure', 'fill_intensity/exclude_negative/p'):.1f} % under",
        f"{value('microstructure', 'fill_intensity/exclude_negative/n_train'):,} orders",
    ],
    "How much order flow": lambda: [
        estimate("hawkes", "train_M2_by_rung/B2", ".3f", "rho", "ci/rho"),
        estimate("hawkes", "test_M2", ".3f", "rho", "ci/rho"),
    ],
    "Does the impact of an order last": lambda: [
        estimate("impact", "propagator", ".2f", "beta", "beta_ci"),
        estimate("impact", "sign_persistence", ".2f", "gamma_test", "gamma_test_ci"),
        estimate("impact", "size", ".2f", "delta", "delta_ci"),
    ],
    "How volatile is the mid": lambda: [
        f"{value('volatility', 'pooled/rk/value'):.1f} ticks",
        interval("volatility", "pooled/rk/ci", ".1f"),
        shown(value("volatility", "pooled/rho1/value"), "+.3f"),
    ],
    "Which of three venues": lambda: [
        "{0:.0f} ms [{2:.0f}, {1:.0f}]".format(-lag()["value"], *(-x for x in lag()["ci_finding"])),
    ],
    "The direction of the next move": lambda: [
        shown(value("prediction-nonlinear", "horizons/1/auc/tree_classifier"), ".3f"),
        estimate(
            "prediction-nonlinear",
            "horizons/1/tests/auc_difference_tree_minus_micro",
            ".3f",
            "mean",
            "ci",
        ),
        *(
            shown(
                value("prediction-nonlinear", f"horizons/{h}/tests/auc_difference_tree_minus_micro/mean"),
                form,
            )
            + f" at {h} s"
            for h, form in ((10, ".3f"), (60, ".4f"))
        ),
    ],
    "Does the micro-price": lambda: [
        f"{100 * value('microprice', f'horizons/{h}/skill/micro_price'):.2f} % at {h} s"
        for h in (1, 10, 60)
    ],
    "Its size": lambda: [
        f"{100 * value('prediction-nonlinear', 'horizons/10/skill/tree'):.1f} %, at 10 s",
    ],
    "Do the signals survive": lambda: [
        f"Of {value('signals', 'trials')} trials",
        f"keeps {value('signals', 'holm_rejections')}",
        f"Hochberg {value('signals', 'bh_rejections')}",
    ],
    "The variance of the next half": lambda: [
        estimate("volatility-forecast", HAR, ".3f", "mean", "ci", -1),
        f"{value('volatility-forecast', HAR + '/days_lower')} of 6 days",
    ],
    "FI-2010, the public": lambda: [
        shown(best("fi2010", "test_f1_mean"), ".3f"),
        f"the best is {best('fi2010-forward', 'f1'):.3f}",
        f"AUC of up to {best('fi2010-forward', 'direction_auc'):.3f}",
    ],
    "Which quoting rule": lambda: [
        shown(value("market-making", QUOTING.format(s)), ".5f") for s in ("S0", "S1", "S2", "S3")
    ],
    "How should a 30-minute": lambda: [
        f"{schedule('TWAP')['sd_bp']:.1f} to {schedule('AC 3')['sd_bp']:.1f} bp",
        f"{value('execution', 'tests/H1/days_below_zero')} of 6 days",
        shown(value("execution", "tests/H2/difference_bp"), ".2f")
        + " bp "
        + interval("execution", "tests/H2/interval_bp", ".2f"),
        f"{schedule('TWAP')['pieces']} half hours",
    ],
    "What does latency cost": lambda: [
        f"by {replay('S2', 10, 'pnl_btc_per_day') / replay('S2', 0, 'pnl_btc_per_day'):.1f}",
        f"{-value('exchange-latency', LATENCY + '/difference'):.2f} bp "
        + interval("exchange-latency", LATENCY + "/interval", ".2f", -1),
    ],
    "Parameters estimated": lambda: [
        f"{value('agent-calibration-validation', 'criteria_test/passed')} of 8",
    ],
    "Eight parameters": lambda: [
        f"{value('simulated-moments-validation', 'criteria_test/passed')} of 8 checks",
        f"{value('simulated-moments-validation', 'criteria_unseen/passed')} of 8 on six",
        f"J = {value('simulated-moments', 'm1/j_statistic'):.0f} on "
        f"{value('simulated-moments', 'm1/j_degrees_of_freedom')} degrees",
    ],
    "The best quotes as": lambda: [
        f"{value('touch-transitions', 'models/fixed_on_test/criteria/passed')} of 5 checks",
        f"{value('touch-transitions-unseen', 'models/fixed/criteria/passed')} of 5 on six",
    ],
    "Standard market |": lambda: [
        estimate("confirmatory", "primary/weights_against_full_depth", ".1f", "mean", "interval"),
        estimate("confirmatory", "primary/weights_against_no_depth", "+.1f", "mean", "interval")
        .replace("[+", "[")
        .replace(", +", ", "),
        f"{value('confirmatory', 'seeds'):,} paired",
    ],
    "Market whose honest": lambda: [
        estimate("confirmatory-informative", f"primary/{k}", ".1f", "mean", "interval")
        for k in ("weights_against_full_depth", "weights_against_no_depth")
    ],
    "Strongest attacker found, standard": lambda: attacker("standard"),
    "Strongest attacker found, informative": lambda: attacker("informative"),
    "As a detector": lambda: [
        shown(value("depth-detector", "settings/standard/scores/first_anonymous/auc/value"), ".3f"),
    ],
    "The variance of the next day": lambda: [
        f"{value('volatility-daily', 'forecasts')} forecasts",
        *(shown(value("volatility-daily", f"mean_loss/qlike/{m}"), ".3f") for m in ("har", "last", "garch")),
    ],
    "Does a quoter that learns": lambda: [
        estimate("learning-quotes", "tests/rule less base", ".5f", "mean", "interval"),
        shown(-value("learning-quotes", "test/rule/result_per_traded_bp"), ".1f"),
        f"{-value('learning-quotes', 'test/base/result_per_traded_bp'):.2f} bp",
        f"p {value('learning-quotes', 'tests/rule less fixed/p'):.3f}",
        f"better on {6 - value('learning-quotes', 'tests/rule less fixed/days_better')} of 6",
    ],
    "A market maker that learns its distance": lambda: [
        estimate("costly-evidence", f"families/main/{m}:limited:rule_less_fixed_width", ".1f", "mean", "interval")
        for m in ("standard", "informative")
    ],
    "Weights learned from": lambda: [
        f"{value('learned-depth', 'tests/learned_less_full/days_above')} of 15",
        estimate("learned-depth", "statistics/learned_less_full", ".4f", "mean", "bootstrap"),
        estimate("learned-depth", "statistics/learned_less_anonymous", ".3f", "mean", "bootstrap"),
    ],
    "On real orders": lambda: [
        estimate("order-level", f"{ORDERS}/anonymous_auc_cancel", ".3f", "mean", "interval"),
        f"{100 * value('order-level', ORDERS + '/anonymous_discount/mean'):.1f} %",
        estimate(
            "order-level", f"{ORDERS}/anonymous_auc_direction_less_full", ".3f", "mean", "interval", -1
        ),
        f"from {value('order-level', ORDERS + '/auc_direction_full/mean'):.3f}",
    ],
}


def best(name: str, key: str) -> float:
    cells = [c[key] for m in load(name)["summary"].values() for c in m.values()]
    return max(c["mean"] if isinstance(c, dict) else c for c in cells)


def attacker(market: str) -> list[str]:
    path = f"families/strongest/{market}:strongest_attack"
    return [
        shown(value("robustness", f"{path}:{FULL}/mean"), "+.0f")
        + " "
        + interval("robustness", f"{path}:{FULL}/interval", ".0f"),
        shown(value("robustness", f"{path}:{NONE}/mean"), ",.0f"),
    ]


@pytest.mark.parametrize("start", CLAIMS)
def test_the_page_states_what_the_result_files_hold(start: str) -> None:
    text = row(start)
    for claim in CLAIMS[start]():
        assert claim in text, (claim, text)


def test_every_result_on_the_page_is_checked() -> None:
    """A row or list item with a figure in it has an entry above."""
    body = PAGE[PAGE.index("## What prices") : PAGE.index("## Commands")]
    items = [
        i.lstrip("|- ")
        for i in re.split(r"\n(?=[|\-#\n!])", body)
        if i.startswith(("| ", "- ")) and not i.startswith(("| Question", "| Model", "| Setting"))
    ]
    unchecked = [i for i in items if not any(i.startswith(s) for s in CLAIMS)]
    # Two statements without a figure.
    assert [u.split()[0] for u in unchecked] == ["Parameters", "The"]
    assert not any(re.search(r"\d", u) for u in unchecked)


def test_the_page_on_real_orders_states_what_its_result_file_holds() -> None:
    page = (DOCS / "order-level.md").read_text(encoding="utf-8")
    s = value("order-level", ORDERS)

    def percent(key: str) -> str:
        low, high = (100 * v for v in s[key]["interval"])
        return f"{100 * s[key]['mean']:.1f} % [{low:.1f}, {high:.1f}]"

    def auc(key: str) -> str:
        return estimate("order-level", f"{ORDERS}/{key}", ".3f", "mean", "interval")

    claims = [
        *(percent(f"{w}_discount") for w in ("anonymous", "owner")),
        *(percent(f"{w}_first_flagged_filled") for w in ("anonymous", "owner")),
        *(auc(f"{w}_auc_cancel") for w in ("anonymous", "owner")),
        *(auc(f"{w}_auc_direction_less_full") for w in ("anonymous", "owner")),
        auc("anonymous_auc_direction_removed"),
        f"{s['near_orders']['mean'] / 1e6:.1f} million",
        f"{s['near_life_q50_s']['mean']:.2f} s",
        "{:.1f} s [{:.1f}, {:.1f}]".format(
            s["near_life_q90_s"]["mean"], *s["near_life_q90_s"]["interval"]
        ),
        f"{100 * s['near_filled']['mean']:.1f} % of orders",
        f"{100 * s['near_filled_by_quantity']['mean']:.1f} % of the quantity",
        f"{100 * s['ends_explained']['mean']:.2f} % of the orders that end",
        f"{100 * s['never_displayed']['mean']:.1f} % of all orders",
        f"{s['judged_hours']['mean']:.1f} hours",
        f"rank correlation {s['rank_correlation']['mean']:.2f}",
        *(
            "| "
            + " | ".join(
                [
                    f"{100 * v['anonymous_discount']['mean']:.1f} %",
                    f"{v['anonymous_auc_cancel']['mean']:.3f}",
                    shown(v["anonymous_auc_direction_less_full"]["mean"], ".3f"),
                    shown(v["owner_auc_direction_less_full"]["mean"], ".3f"),
                ]
            )
            + " |"
            for v in (x["statistics"] for x in value("order-level", "variants").values())
        ),
    ]
    text = " ".join(page.split())
    assert [c for c in claims if c not in text] == []


def test_every_command_on_the_page_names_a_module_and_a_result_file() -> None:
    block = PAGE[PAGE.index("```bash") :].replace("\\\n", " ")
    commands = [line for line in block.splitlines() if line.startswith("python -m ")]
    package = DOCS.parent / "analysis" / "sentinel_analysis"
    assert len(commands) == 13
    for line in commands:
        module = line.split()[2].removeprefix("$M.").replace(".", "/")
        assert (package / f"{module}.py").is_file(), line
        assert (DOCS / "evidence" / line.split("--out $E/")[1].split()[0]).is_file(), line
