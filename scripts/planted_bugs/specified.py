"""The bugs that the TLA+ specifications plant in themselves, at the matching place of the code.

Each entry: part of the engine, the check of `spec/check.py` that plants the
same bug in the specification, and the places as (file, text, text with the
switch). `@` becomes the bug's number. Off, every place does what it did.
"""

BOOK, SEQ, GATE = "core/src/book.rs", "gateway/src/consensus.rs", "gateway/src/gateway.rs"
MONITOR, REPLICA, PROOF = "gateway/src/replication.rs", "bft/src/replica.rs", "bft/src/proof.rs"
ON = "crate::planted::on(@)"


def also(old: str, more: str) -> str:
    """The condition holds as well when the bug is on."""
    return f"({old} || {ON}{more})"


_core = [
    ("lifo", [(BOOK, "let slot = level.head;\n        let resting", f"let slot = if {ON} {{ level.tail }} else {{ level.head }};\n        let resting")]),
    ("taker-price", [(BOOK, "            price,\n            quantity: fill_qty,", f"            price: if {ON} {{ order.price }} else {{ price }},\n            quantity: fill_qty,")]),
    ("no-reduce", [(BOOK, "        resting.quantity -= fill_qty;\n", f"        if !{ON} || resting.quantity == fill_qty {{ resting.quantity -= fill_qty; }}\n")]),
    ("keep-filled", [(BOOK, "        if resting.quantity == 0 {\n", f"        if resting.quantity == 0 && {ON} {{ break; }}\n        if resting.quantity == 0 {{\n")]),
    ("strict-cross", [(BOOK, "|p| limit >= p,", f"|p| if {ON} {{ limit > p }} else {{ limit >= p }},"),
                      (BOOK, "|p| limit <= p,", f"|p| if {ON} {{ limit < p }} else {{ limit <= p }},")]),
    ("swap-owners", [(BOOK, "            maker_agent_id: resting.agent_id,\n            taker_agent_id: order.agent_id,\n",
                      f"            maker_agent_id: if {ON} {{ order.agent_id }} else {{ resting.agent_id }},\n"
                      f"            taker_agent_id: if {ON} {{ resting.agent_id }} else {{ order.agent_id }},\n")]),
    ("requeue-partial", [(BOOK, "            slab.remove(level, slot);\n            filled(id);\n        }\n",
                          "            slab.remove(level, slot);\n            filled(id);\n        }"
                          f" else if {ON} {{\n            let again = *resting;\n            slab.remove(level, slot);\n            slab.push_back(level, again);\n        }}\n")]),
    ("cancel-level", [(BOOK, "        if let Some(level) = levels.get_mut(&price) {\n            self.slab.remove(level, slot);\n",
                       f"        if let Some(level) = levels.get_mut(&price) {{\n            if !{ON} {{ self.slab.remove(level, slot); }}\n"
                       f"            while {ON} && !level.is_empty() {{\n                let s = level.head;\n"
                       "                let id = self.slab.nodes[s].order.id;\n                self.orders.remove(&id);\n"
                       "                self.slab.remove(level, s);\n            }\n")]),
]

_sequencer = [
    ("seq-vote-twice", [(SEQ, "self.voted_for.is_none_or(|v| v == from);", also("self.voted_for.is_none_or(|v| v == from)", "") + ";")]),
    ("seq-stale-vote", [(SEQ, "term == self.term && free && up_to_date;", f"term == self.term && free && {also('up_to_date', '')};")]),
    ("seq-no-majority", [(SEQ, "held.get(self.quorum - 1)", f"held.get(if {ON} {{ 0 }} else {{ self.quorum - 1 }})")]),
    ("seq-any-term", [(SEQ, "n > self.commit && self.term_at(n) == Some(self.term)", f"n > self.commit && {also('self.term_at(n) == Some(self.term)', '')}")]),
    ("seq-truncate-late", [(SEQ, "if self.term_at(e.seq) == Some(e.term) {", f"if self.term_at(e.seq) == Some(e.term) && !({ON} && e.seq > self.commit) {{")]),
    ("seq-older-term", [(SEQ, "        if term < self.term {\n            out.push(reply(self.term, false, 0));", f"        if term < self.term && !{ON} {{\n            out.push(reply(self.term, false, 0));")]),
    ("seq-output-early", [(SEQ, "is_some_and(|(i, _)| *i <= self.commit)", f"is_some_and(|(i, _)| *i <= self.commit || {ON})")]),
    ("seq-no-rollback", [(SEQ, "            self.held.clear();\n            let conns", f"            if !{ON} {{ self.held.clear(); }}\n            let conns")]),
    ("seq-ack-not-durable", [(SEQ, "self.verified.min(self.wal.durable_seq())", f"if {ON} {{ self.verified }} else {{ self.verified.min(self.wal.durable_seq()) }}")]),
    ("seq-vote-lost", [(SEQ, "                self.voted_for = Some(from);\n                if !self.persist() {", f"                self.voted_for = Some(from);\n                if !{ON} && !self.persist() {{")]),
    ("seq-commit-beyond", [(SEQ, "let to = commit.min(end);", f"let to = commit.min(if {ON} {{ self.last_index() }} else {{ end }});")]),
    ("seq-no-dedup", [(GATE, "                if seq < s.next_expected {\n", f"                if seq < s.next_expected && !{ON} {{\n")]),
    ("seq-live-no-retry", [(SEQ, "            if index <= p.sent {\n", f"            if index <= p.sent && !{ON} {{\n")]),
]

_comparison = [
    ("div-plurality", [(MONITOR, ".find(|(_, n)| 2 * **n > live.len())", f".find(|(_, n)| if {ON} {{ counts.values().all(|m| m <= *n) }} else {{ 2 * **n > live.len() }})")]),
    ("div-no-flag", [(MONITOR, "                if *h != agreed {\n", f"                if *h != agreed && !{ON} {{\n")]),
    ("div-any-source", [(MONITOR, ".find(|r| self.agreed_last.contains(r))", f".find(|r| self.agreed_last.contains(r) || {ON})")]),
]

_ordering = [
    ("bft-few-prepares", [(REPLICA, "let need = 2 * self.f();", f"let need = 2 * self.f() - usize::from({ON});"),
                          (PROOF, "signers.len() >= 2 * self.f as usize\n", f"signers.len() + usize::from({ON}) >= 2 * self.f as usize\n")]),
    ("bft-few-commits", [(REPLICA, ".filter(|(_, set)| set.len() >= quorum)", f".filter(|(_, set)| set.len() + usize::from({ON}) >= quorum)")]),
    ("bft-few-checkpoints", [(REPLICA, ".find(|(_, v)| v.len() >= quorum)", f".find(|(_, v)| v.len() + 2 * usize::from({ON}) >= quorum)"),
                             (PROOF, "signers.len() >= self.quorum()\n", f"signers.len() + 2 * usize::from({ON}) >= self.quorum()\n")]),
    ("bft-accept-forged", [(REPLICA, "            if !self.request_valid(r) {\n                forged = true;", f"            if !self.request_valid(r) {{\n                forged = !{ON};")]),
    ("bft-small-new-view", [(REPLICA, "if set.len() < self.quorum() {", f"if set.len() + usize::from({ON}) < self.quorum() {{"),
                            (REPLICA, "set.values().take(self.quorum()).cloned()", f"set.values().take(self.quorum() - usize::from({ON})).cloned()"),
                            (PROOF, "if signers.len() < self.quorum() {\n            return Err(\"new view: fewer", f"if signers.len() + usize::from({ON}) < self.quorum() {{\n            return Err(\"new view: fewer")]),
    ("bft-unchecked-new-view", [(REPLICA, "if self.cfg.verifier.new_view_ok(&nv).is_err() {", f"if !{ON} && self.cfg.verifier.new_view_ok(&nv).is_err() {{")]),
    ("bft-unchecked-certificates", [(PROOF, "if !self.prepared_ok(p) {", f"if !{ON} && !self.prepared_ok(p) {{")]),
    ("bft-drop-prepared", [(PROOF, "            Some(&(_, digest, batch)) => out.push((s, digest, batch.clone())),", f"            Some(&(_, digest, batch)) if !{ON} => out.push((s, digest, batch.clone())),"),
                           (PROOF, "            None => out.push((s, empty, Vec::new())),", "            _ => out.push((s, empty, Vec::new())),")]),
    ("bft-oldest-view", [(PROOF, "h.view > view || (h", f"(if {ON} {{ h.view < view }} else {{ h.view > view }}) || (h")]),
    ("bft-oldest-checkpoint", [(PROOF, "let min_s = vcs.iter().map(|vc| vc.stable_seq).max().unwrap_or(0);",
                                f"let stable = vcs.iter().map(|vc| vc.stable_seq);\n    let min_s = if {ON} {{ stable.min() }} else {{ stable.max() }}.unwrap_or(0);")]),
    ("bft-vote-after-leaving", [(REPLICA, "fn check_prepared(&mut self, seq: u64) {\n        let view = self.view;", "fn check_prepared(&mut self, seq: u64, view: u64) {"),
                                (REPLICA, "self.check_prepared(h.seq);", f"let view = if {ON} {{ h.view }} else {{ self.view }};\n        self.check_prepared(h.seq, view);"),
                                (REPLICA, "        if v.phase == Phase::Prepare && v.view == self.view && !self.changing {\n            self.check_prepared(v.seq);",
                                 f"        let mine = if {ON} {{ v.view <= self.view }} else {{ v.view == self.view && !self.changing }};\n"
                                 "        if v.phase == Phase::Prepare && mine {\n            self.check_prepared(v.seq, v.view);")]),
    ("bft-forget-accepted", [(REPLICA, "                slot.accepted.insert(h.view, h);\n                if backup {", f"                if !{ON} {{\n                    slot.accepted.insert(h.view, h);\n                }}\n                if !{ON} && backup {{")]),
    ("bft-forget-prepared", [(REPLICA, "Kept::Prepared { header, prepares } => {\n                if header.seq <= self.stable_seq {", f"Kept::Prepared {{ header, prepares }} => {{\n                if header.seq <= self.stable_seq || {ON} {{")]),
    ("bft-forget-leaving", [(REPLICA, "            Kept::Leaving(view) => {\n                self.view = view;\n                self.changing = true;\n", f"            Kept::Leaving(view) => {{\n                if !{ON} {{\n                    self.view = view;\n                    self.changing = true;\n                }}\n")]),
    ("bft-forget-new-view", [(REPLICA, "                for p in &nv.proposals {\n                    self.remember(", f"                for p in nv.proposals.iter().filter(|_| !{ON}) {{\n                    self.remember(")]),
    ("bft-keep-part", [(REPLICA, "        self.keep(Kept::Entered(Box::new(nv.clone())));\n",
                        f"        let mut kept = nv.clone();\n        let own = self.stable_seq;\n        kept.proposals.retain(|p| p.header.seq > own || !{ON});\n        self.keep(Kept::Entered(Box::new(kept)));\n")]),
    ("bft-second-new-view", [(REPLICA, "        if self.sent_new_view.contains(&v) {", f"        if !{ON} && self.sent_new_view.contains(&v) {{"),
                             (REPLICA, "            // The sender is behind: give it the new view of this view.\n",
                              f"            if {ON} && vc.view == self.view && self.primary(vc.view) == self.cfg.id && self.cfg.verifier.view_change_ok(&vc).is_ok() {{\n"
                              "                let (v, own) = (vc.view, self.view_change(vc.view));\n"
                              "                let set = self.vcs.entry(v).or_default();\n"
                              "                set.insert(own.replica, own);\n                set.insert(vc.replica, vc);\n"
                              "                self.try_new_view(v);\n                return;\n            }\n")]),
]

SPECIFIED = (
    [("matching core", *b) for b in _core]
    + [("crash-tolerant sequencer" if b[0] != "seq-no-dedup" else "sessions and exchange", *b) for b in _sequencer]
    + [("replica comparison", *b) for b in _comparison]
    + [("lie-tolerant ordering", *b) for b in _ordering]
)
