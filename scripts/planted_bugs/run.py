"""Runs every check of the engine against every planted bug, one bug at a time (Linux).

    python3 run.py --engine COPY --target DIR --fuzz-target DIR --corpora DIR \\
                   --out results.jsonl [--workers 6] [--only 1,2] [--baseline 3]

COPY holds `planted.json` from `plant.py`, DIR the release builds of its tests,
programs and fuzz targets. Each line of the output is one bug (0: no bug) with
what each check did. Bugs already in the output are skipped, so a stopped run
goes on where it was. Checks that run until they are stopped have the same
time for every bug, `BUDGET` seconds of one process.
"""

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from queue import Queue

BUDGET = 60
MEMORY_KB = 3_000_000
# Programs with many threads reserve far more than they use: for them the memory in use is watched.
NETWORK_RESERVED_KB = 12_000_000
# A loopback network of its own, and an own folder where the tests expect theirs (its path is compiled in),
# so that copies of a program that run at once do not take each other's ports or remove each other's files.
OWN = ["unshare", "-n", "-m", "sh", "-c", 'ip link set lo up; mount --bind "$1" "$2" && shift 2 && exec "$@"', "sh"]

# Tests by what they compare the code with. Every other test is an example:
# a situation written by hand with the outcome expected.
GENERATED = """book_matches_reference book_matches_reference_on_a_long_seeded_run test_conservation
test_no_negative_cash_and_assets test_price_time_priority records_round_trip random_bytes_never_panic_the_readers
a_log_cut_at_every_offset_recovers_the_whole_records_before_the_cut
real_files_cut_at_every_offset_of_the_last_segment_recover every_single_bit_flip_is_an_error_naming_the_file
seeded_crashes_recover_the_state_of_the_durable_requests snapshot_state_round_trips
a_crash_at_any_step_of_snapshots_and_removal_loses_nothing feed_messages_round_trip feed_requests_round_trip
random_bytes_never_panic a_feed_stream_cut_anywhere_decodes_the_same
subscribers_rebuild_the_book_through_lossy_channels model_agrees_with_the_exchange
model_agrees_on_confirmations_and_old_order_ids client_messages_round_trip server_messages_round_trip
a_stream_split_anywhere_decodes_the_same replicas_agree_with_a_single_gateway_at_every_checkpoint
every_single_bit_flip_of_a_frame_is_rejected random_flips_on_the_links_change_nothing
reference_agrees_over_random_runs a_gateway_rebuilt_from_its_state_continues_identically
seeded_crashes_recover_positions_kills_and_rate_windows a_crash_at_any_operation_leaves_the_old_or_the_new""".split()
REPLAY = ["specification_behaviours_replay_through_the_book"]
SIMULATED = """a_cluster_without_faults_answers_every_request clusters_with_faults_keep_every_property
a_run_replays_exactly_from_its_seed every_sync_policy_keeps_every_property
clusters_with_deferred_syncs_keep_every_property observers_change_nothing_the_cluster_does
subscribers_and_replicas_end_with_the_committed_state the_feed_recovers_from_loss
without_faults_the_feed_loses_nothing a_replica_wrong_after_the_last_checkpoint_is_reported
a_replica_that_misapplies_is_flagged_at_the_next_checkpoint a_publisher_that_skips_a_record_leaves_wrong_books
a_changed_simulated_history_is_rejected a_seed_with_clock_skew_replays
every_behaviour_keeps_agreement_and_convicts_provable_faults replicas_agree_when_clients_confirm_their_reports
seven_replicas_tolerate_two_faulty_ones remembered_signatures_change_no_run a_run_replays_from_its_seed
a_silent_primary_is_replaced_by_a_view_change writing_changes_nothing_that_is_said
a_replica_started_again_never_contradicts_itself a_replica_far_behind_catches_up""".split()
NETWORK_PROGRAMS = "consensus_tcp feed_tcp tcp risk_tcp tail net telemetry".split()
NETWORK = """replicas_on_threads_agree replication_over_loopback_tcp a_restarted_server_recovers_and_replays_missed_reports
a_log_failure_stops_the_server_before_the_outputs_are_sent a_client_confirms_by_itself
a_client_that_only_stops_sending_gets_all_its_reports a_flooding_client_fills_only_its_own_slots
tests::a_slow_greeting_is_waited_for tests::replies_wait_for_the_disk""".split()
NETWORK_MODULES = ("intake::", "outbox::", "feed_server::", "storage::", "net::")
CLASSES = ["examples", "generated input", "replay of the model", "simulated clusters in the tests", "network"]
BEHAVIOURS: list[str] = []


def test_class(program: str, name: str) -> str:
    short = name.split("::")[-1]
    if program in NETWORK_PROGRAMS or short in NETWORK or name in NETWORK or name.startswith(NETWORK_MODULES):
        return "network"
    if short in REPLAY:
        return "replay of the model"
    if short in SIMULATED:
        return "simulated clusters in the tests"
    return "generated input" if short in GENERATED else "examples"


def limits(reserved_kb):
    import resource
    resource.setrlimit(resource.RLIMIT_AS, (reserved_kb * 1024,) * 2)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    os.nice(10)


def in_use_kb(pid) -> int:
    try:
        return int(re.search(r"VmRSS:\s+(\d+)", Path(f"/proc/{pid}/status").read_text()).group(1))
    except (OSError, AttributeError):
        return 0


def call(args, env, timeout, cwd, reserved_kb=MEMORY_KB) -> tuple[int | None, str]:
    """Exit status (None: stopped at the time or memory limit) and output."""
    p = subprocess.Popen([str(a) for a in args], env=env, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                         preexec_fn=lambda: limits(reserved_kb), start_new_session=True)
    end = time.time() + timeout
    while True:
        try:
            out, _ = p.communicate(timeout=0.25)
            code = p.returncode
            break
        except subprocess.TimeoutExpired:
            if time.time() > end or in_use_kb(p.pid) > MEMORY_KB:
                os.killpg(p.pid, signal.SIGKILL)
                out, _ = p.communicate()
                code = None
                break
    return code, out[-200_000:].decode("utf-8", "replace")


class Runner:
    def __init__(self, a):
        self.a = a
        self.programs = {}
        for path in sorted((a.target / "release/deps").iterdir()):
            m = re.fullmatch(r"([a-z_]+)-[0-9a-f]{16}", path.name)
            if m and os.access(path, os.X_OK) and path.is_file():
                out = subprocess.run([path, "--list"], capture_output=True, text=True).stdout
                names = re.findall(r"^(.+): test$", out, re.M)
                if names:
                    key = m.group(1)
                    if key in self.programs:
                        key += "'"
                    self.programs[key] = (path, names)
        self.groups = {c: {} for c in CLASSES}
        for key, (path, names) in self.programs.items():
            for n in names:
                self.groups[test_class(key, n)].setdefault(key, []).append(n)
        self.fuzz = sorted(p for p in (a.fuzz_target / "x86_64-unknown-linux-gnu/release").iterdir()
                           if p.is_file() and os.access(p, os.X_OK) and "." not in p.name)

    def tests(self, group, env, cwd) -> dict:
        failed, t = [], time.time()
        reserved = NETWORK_RESERVED_KB if group == "network" else MEMORY_KB
        first = None
        for key, names in self.groups[group].items():
            files = Path(cwd) / "files"
            files.mkdir(exist_ok=True)
            program = [*OWN, files, Path(self.a.target) / "tmp", self.programs[key][0]]
            code, out = call([*program, "--test-threads", "1", "--exact", *names], env, 600, cwd, reserved)
            bad = re.findall(r"^test (\S+)(?: - should panic)? \.\.\. FAILED", out, re.M)
            if code != 0 and not bad:
                done = re.findall(r"^test (\S+) .*\.\.\. (?:ok|ignored)", out, re.M)
                left = [n for n in names if n not in done]
                bad = [f"{left[0] if left else '?'} ({'time limit' if code is None else 'died'})"]
            if bad and group == "network":
                # These depend on timing: a failure counts if it comes again.
                again = []
                for n in {b.split(" ")[0] for b in bad}:
                    c, _ = call([*program, "--test-threads", "1", "--exact", n], env, 300, cwd, reserved)
                    if c != 0:
                        again.append(n)
                bad = again
            if bad and first is None:
                first = round(time.time() - t, 1)
            failed += [f"{key}::{b}" for b in bad]
        return {"caught": bool(failed), "by": failed, "after": first, "seconds": round(time.time() - t, 1)}

    def until(self, blocks, env, cwd) -> dict:
        """Runs one block after the other until one fails or the time is over."""
        t, n = time.time(), 0
        for args in blocks:
            left = BUDGET - (time.time() - t)
            if left <= 0:
                break
            n += 1
            code, out = call(args, env, BUDGET, cwd)
            if code != 0:
                why = "time limit" if code is None else next(
                    (l for l in reversed(out.splitlines()) if l.strip() and not l.startswith("summary")), "")[:300]
                rows = [l for l in out.splitlines() if re.match(r"\d+,", l) or re.match(r"[a-z-]+,\d", l)]
                bad = [r.rsplit(",", 1)[-1][:300] for r in rows if not r.endswith(",")]
                return {"caught": True, "by": [" ".join(map(str, args[1:])), *(bad[:2] or [why])],
                        "after": round(time.time() - t, 1), "blocks": n}
        return {"caught": False, "by": [], "after": None, "blocks": n}

    def campaign(self, history):
        exe = self.a.target / "release/consensus_campaign"
        off = [] if history else ["--no-history-check"]
        k = 0
        while True:
            yield [exe, "--nodes", 3, "--seeds", f"{20001 + 10 * k}..{20010 + 10 * k}", "--threads", 1, "--skew", 0.05,
                   "--resend-all", 0.5, "--confirm-every", 50, "--deferred-sync", "--subscribers", 1, "--replicas", 3, *off]
            yield [exe, "--nodes", 5, "--seeds", f"{30001 + 5 * k}..{30005 + 5 * k}", "--threads", 1, "--skew", 0.05,
                   "--resend-all", 0.5, "--policy", "every16", *off]
            k += 1

    def ordering(self, program, *more):
        exe = self.a.target / "release" / program
        seed = 40001
        while True:
            for b in BEHAVIOURS:
                yield [exe, "--n", 4, "--from", seed, "--seeds", 1, "--behaviour", b, *more]
            seed += 1

    def fuzzing(self, env, cwd) -> dict:
        by, after, t = [], None, time.time()
        for exe in self.fuzz:
            new = Path(cwd) / f"new-{exe.name}"
            new.mkdir(exist_ok=True)
            kept = self.a.corpora / exe.name / "corpus"
            t0 = time.time()
            code, out = call([exe, new, *([kept] if kept.exists() else []), f"-max_total_time={BUDGET}", "-timeout=20",
                              f"-artifact_prefix={cwd}/", "-seed=1", "-print_final_stats=1"], env, BUDGET + 120, cwd)
            if code != 0:
                m = re.search(r"panicked at ([^\n]*)\n([^\n]*)", out) or re.search(r"(ERROR: libFuzzer[^\n]*)", out)
                why = " ".join(m.groups())[:200] if m else ("time limit" if code is None else f"exit {code}")
                by.append(f"{exe.name}: {why}")
                spent = round(time.time() - t0, 1)
                after = spent if after is None else min(after, spent)
        return {"caught": bool(by), "by": by, "after": after, "seconds": round(time.time() - t, 1)}

    def bug(self, number, slot) -> dict:
        work = self.a.work / f"slot{slot}"
        shutil.rmtree(work, ignore_errors=True)
        work.mkdir(parents=True)
        env = dict(os.environ, PLANTED=str(number), TMPDIR=str(work), RUST_BACKTRACE="0")
        cwd, t, checks = str(work), time.time(), {}
        for c in self.a.classes.split(",") if self.a.classes else CLASSES:
            checks[c] = self.tests(c, env, cwd)
        if self.a.classes:
            return {"id": number, "checks": checks, "seconds": round(time.time() - t, 1)}
        checks["fault simulation"] = self.until(self.campaign(False), env, cwd)
        checks["fault simulation with the history check"] = self.until(self.campaign(True), env, cwd)
        checks["simulation with a lying replica"] = self.until(self.ordering("bft_campaign"), env, cwd)
        checks["stop at every write"] = self.until(self.ordering("bft_restarts", "--requests", 5, "--workers", 1), env, cwd)
        checks["fuzzing"] = self.fuzzing(env, cwd)
        shutil.rmtree(work, ignore_errors=True)
        return {"id": number, "checks": checks, "seconds": round(time.time() - t, 1), "at": time.strftime("%Y-%m-%d %H:%M")}


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for f in ("engine", "target", "fuzz-target", "corpora", "out"):
        p.add_argument(f"--{f}", type=Path, required=True)
    p.add_argument("--work", type=Path, default=Path("/root/planted-work"))
    p.add_argument("--workers", type=int, default=6)
    p.add_argument("--only", default="")
    p.add_argument("--baseline", type=int, default=0, help="instead, this many runs without a bug")
    p.add_argument("--classes", default="", help="only these classes of tests, to try out")
    a = p.parse_args()
    source = (a.engine / "crates/bft/src/faults.rs").read_text(encoding="utf-8")
    BEHAVIOURS.extend(re.findall(r'Behaviour::\w+ => "([a-z-]+)"', source))
    assert len(BEHAVIOURS) >= 8, BEHAVIOURS
    r = Runner(a)
    print({c: sum(map(len, g.values())) for c, g in r.groups.items()}, [f.name for f in r.fuzz], BEHAVIOURS, flush=True)
    if a.baseline:
        todo = [0] * a.baseline
    else:
        todo = [b["id"] for b in json.loads((a.engine / "planted.json").read_text(encoding="utf-8"))["bugs"]]
        if a.only:
            todo = [int(x) for x in a.only.split(",")]
        done = {json.loads(l)["id"] for l in a.out.read_text().splitlines()} if a.out.exists() else set()
        todo = [i for i in todo if i not in done]
    slots = Queue()
    for s in range(a.workers):
        slots.put(s)

    def one(i):
        s = slots.get()
        try:
            return r.bug(i, s)
        finally:
            slots.put(s)

    with ThreadPoolExecutor(a.workers) as pool, open(a.out, "a") as out:
        for f in as_completed([pool.submit(one, i) for i in todo]):
            res = f.result()
            out.write(json.dumps(res) + "\n")
            out.flush()
            print(res.get("at", ""), res["id"], [c for c, v in res["checks"].items() if v["caught"]], f"{res['seconds']:.0f} s", flush=True)


if __name__ == "__main__":
    main()
