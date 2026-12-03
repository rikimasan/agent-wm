# agent-harness — Repo Development Invariants

Repo-local only (excluded from published `package.json` `files`; keep shipped `src/rules/agent-rules.md` lean and prose-minimal).

## Core Principles
- **Primitives Over Prose:** Build accurate, composable primitives and predictable environments for models and humans rather than steering with instructions and prose.
- **Weakest-Hypothesis Narrowing:** Start from the weakest hypothesis consistent with evidence, then narrow it using the strongest signal available—tools, senses, and well-designed blind LLM proxies when reality can answer; direct questions to the user when only intent/goals can narrow it.
- **Bitter Lesson:** Embrace model scaling and generalist methods over brittle rules/checklists; recognize that well-designed LLM proxies are often a stronger signal than human intuition.
- **Goodhart:** Stay focused on the real goal rather than optimizing proxy metrics (unit tests alone, saturated 100%-outcome checks, token noise); keep frozen `split: "test"` held-out tasks uncontaminated.
- **Defeasibility:** Resist deference to authority—treat prior designs, conventions, user instincts, and existing tools/axes as provisional hypotheses to revise or subtract when counter-evidence arrives.
- **Metacognition:** Continuously check whether current actions actually align with the goal and inspect your own reasoning stream to catch drift early.
- **Theory of Mind:** Reinterpret deliverables from the perspective of a zero-context user (`blind-check`), never from author memory alone.
- **Unify Human & Agent:** Never split features into a "human-only GUI" vs. an "agent-only CLI". Humans, agents, and blind consumers (`blind-check surface`) must share the same `agent-wm` surface and the same workflow-optimization primitives (flamegraphs, fleet telemetry, blind-consumer traces).
- **Relieve Restrictions Over Workarounds:** Never settle for "within the restrictions of this environment, I'll make the best I can." Always ask *"what do I need to relieve this restriction?"* — whether that means targeting Linux-native instead of hacking around macOS, installing missing tools, or explicitly asking the user to unblock an environment/permission boundary.

## Environment & Single-Purpose Tool Boundaries
- **Shipped senses (`bin/`):** General-purpose, single-purpose sensory and verification primitives shipped inside the harness so environments don't limit the model. Every sense is defeasible—keep what helps narrow hypotheses on real tasks, subtract what doesn't.
- **Shared tools (`~/.agent-harness/shared-tools`):** Writable self-extension layer, on PATH only for agents the harness launches, where agents build new cross-project tools; proven general senses graduate into shipped `bin/`. The harness never writes global agent config.
- **`blind-check`:** Zero-context behavioral trace recorder only (`surface`, `user`). Emits objective telemetry (reasoning trace, action timeline, tokens needed, retries/errors, workflow flamechart, optional deterministic `--verify-cmd`) — never subjective LLM grades, static code review, or overlapping DOM/schema senses. Keep zero-token senses (`data-probe`, `agent-harness profile`) strictly separate.
- **`SessionStart`:** Truthful, concise live environment & affordance snapshot (zero prose bloat).
- **`evals/graduated-scoreboard.ts` (kept in the private development repo):** Living taxonomy of model failure classes (axes)—revise or trim defeasibly as evidence changes.
