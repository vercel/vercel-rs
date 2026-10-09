# Self-Review

The change's author owns selecting the review scope, checking evidence and resolving findings before handoff. Apply this method to the change at hand; the examples illustrate reasoning, not a complete list of possible defects.

In [[dev-process#Workflow]], establish the contract before implementation. When the task is ready for delivery and its checks are complete, the implementing agent performs a separate critical pass from a reviewer's perspective: question the original assumptions and review the complete change against its intended base, including committed, staged and unstaged work. Follow its effects into code and docs that were not modified.

Review at the level of a completed task, not each prompt or intermediate update. Clarifications and ongoing discussion do not restart the review. For follow-up edits to reviewed work, review the edits and their effects; repeat the full review only when they invalidate earlier conclusions or substantially change the scope.

Derive review questions from the actual change and its dependencies. Include design and usability as well as correctness: check whether the added complexity serves the intended use. For documentation or tooling changes, trace the reader's or tool's workflow instead of a request's execution. The creator is responsible for this pass without waiting for a human reviewer to supply the questions.

## Establish The Contract

Start with what the caller should observe, independently of how the implementation happens to work.

Identify the intended result, meaningful failure outcomes and the scope of each relevant option. Separate requirements and reference-SDK behaviour from assumptions and implementation choices. Where compatibility matters, check the specific reference behaviour instead of inferring it from a familiar API name.

Choose the important invariants for this change: what must remain true for the result to count as correct? For example, returning success must not conceal missing data. Use these invariants to guide implementation and validation.

## Trace The Behaviour

Follow affected entry points through their dependencies to the final result. The diff identifies where to start; unchanged helpers, adapters or instructions can still determine the behaviour.

At each state or ownership transition, check what is retained, reset or discarded, which work can proceed, and how errors reach the caller. Pay particular attention when a logical operation spans several requests, tasks or retries: a guarantee made by one component may not hold for the whole operation.

Check interactions rather than assuming individually reasonable components compose safely. For example, a callback that synchronously waits for work on its own executor can prevent that work from ever running.

## Try To Falsify The Contract

Derive plausible counterexamples from the execution path, then use code inspection or targeted tests to establish whether they violate the contract.

Vary the conditions around the relevant boundary: missing input, partial progress, interrupted work or a state change while work is pending. Choose cases that challenge an invariant, not cases that merely reproduce the implementation's current output.

Assert the caller-visible outcome. Equal byte counts do not prove equal content; a stored deadline does not prove when a pending timer fires. Make the test capable of detecting the failure under examination, using an independent watchdog when execution itself may block ([[dev-process#Testing]]).

## Review As A Caller

Read the public documentation for every affected API, including unchanged documentation, without filling gaps from this graph or private code. Then compare the behaviour a caller would infer with the traced implementation.

Can a caller determine defaults, scope, failure behaviour and relevant execution constraints from the method's docs or a direct link? A familiar name or a compiling example is not enough. Keep design rationale in the relevant design sections, and place usage-critical contracts in public docs.

Walk examples as recipes and check their literal promises. Ask what happens when preparation fails or the data exceeds the illustrated case; a convenient fallback or single-page example can silently contradict the promised result.

For process documentation, verify who starts each step, how they discover it, what action it requires and what counts as completion. A linked file alone does not establish that the intended reader will reach and use it.

## Close The Loop

Fix defects and documentation gaps, rerun affected checks, and review the revised diff. Check other affected uses of faulty shared logic and whether the fix introduced new gaps.

Match the strength of each claim to its evidence. Distinguish what compilation, mocks and live tests establish; do not infer service behaviour from local fixtures. Validation commands must include the features and prerequisite builds needed to reproduce the claimed coverage.

Finish when the relevant promises have been checked and no known material defect within the task's scope remains unresolved. If a decision or external blocker requires user input, present the specific issue, evidence and recommendation; identify the unresolved limitation instead of claiming the change is ready. This is an evidence-based stopping point, not a guarantee that no bugs remain.

Separate demonstrated defects from hypotheses and optional design preferences. No separate review report or unrelated tests are required.
