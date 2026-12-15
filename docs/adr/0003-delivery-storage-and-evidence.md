# ADR 0003: Delivery, Storage and Evidence

Status: frozen V4-SPEC-V5; M1 engine and fake contract implementation pending.

The eventual engine uses one admitted SQLite writer, WAL/NORMAL, pure body/hash/
FTS and trace sidecars. No receipt API or hook: positive input acceptance is
submitted; an audited reply is acknowledgement, not comprehension.

Only a backend-positive blocked report refuses input, loudly as agent_blocked.
Other states and absent status preserve typing+Enter behavior. Explicit per-send
force overrides only blocked and is audited. There is no screen/draft guard.
Target slots end within five seconds on all paths; unknown outcomes never create
an indefinite fence or automatic resend. Request IDs reconcile one attempt.

Each host runs its own backend plus zynk and local ledger/order. Cross-host
requests use only the backend's existing link held by either side, carrying
both directions. No independent SSH, ad-hoc address, key/secret, sequencer,
replication, background sync or offline queue. Origin records before contact;
destination deduplicates/records before input. Same-ID retry reconciles, never
retypes. Real nine-pair-per-direction product proof remains mandatory in M3.

Baseline migrations 0001-0005 stay byte-identical; appended DDL needs Major
review before implementation. New lineage never opens a v3 or foreign DB.
Explicit historical readers use query-only connections and write no outcomes.

P10's final-SHA evidence model is binding in WORKFLOW.md. Review correction
rounds use red-first/focused native checks; final Major evidence follows code
approval. M0's bounded raw evidence is archived, never renamed product proof.
