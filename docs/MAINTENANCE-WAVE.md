# Kurokeep maintenance waves

Run a bounded maintenance wave in the Kurokeep T3 project. Review, revise, and
land pending Kurokeep work. Improve the private skills catalog when this run
reveals a reusable correction. Default to one delivery wave per invocation.
Repeat this prompt to start the next wave from fresh evidence.

1. Read the current repository instructions, roadmap, and delivery gates.
   Fetch the remote refs. Inventory open PRs, branches, commits, dirty files,
   and worktrees. Record the exact base and head for each candidate. Check
   ancestry and patch equivalence before carrying work forward. Preserve
   active, conflicting, and unrelated edits. Account for every pending item
   as ready, already integrated, deferred with a reason, or blocked.
2. Use Astra as a read-only advisor to map dependencies, pick the merge order,
   and propose the next small feature and quality improvements from current
   evidence. Use Claude Opus for implementation in isolated, explicitly owned
   worktrees. Verify the actual provider and model when the runner exposes it.
   Report any unavailable named model and proceed only with independent work
   that does not need that model. Never substitute silently.
3. First finish ready pending work. Run independent quality and product lanes
   concurrently where they have disjoint ownership. Choose small changes that
   solve a demonstrated problem or deliver a documented user outcome. Prefer
   deletion or simpler existing code when behavior can be preserved. Preserve
   public contracts, migrations, fail-closed authorization, accounting, and
   test value. Use disposable fixtures for verification and zero paid product
   provider calls. Leave new feature ideas in the next-wave queue when scope or
   acceptance is unresolved.
4. Use the current Orchestrate Agents, Ponytail, and applicable review and
   testing skills. Capture a repeatable workflow gap with its evidence. Search
   the private skills catalog for the owning guidance and improve that skill
   in its own worktree. Use its authoring and validation gates. Keep private
   code, receipts, credentials, and machine paths out of shared guidance.
5. Run affected checks and the full repository gate. Obtain independent review
   of the exact head. Verify protected-branch checks and unresolved threads.
   Push and merge authorized work through PRs with an exact-head guard. Review
   again if the head changes and recheck integration if the base moves. Verify
   the post-merge tree. Apply the private catalog's delivery rules separately.
   Keep both repositories private. This prompt grants no authority to tag,
   deploy, publish publicly, delete branches, or modify unrelated work.
6. Record PRs and exact SHAs, executed models, decisions, and evidence. Report
   failed, unavailable, and unrun checks separately. Leave a ranked next-wave
   queue with dependencies and acceptance conditions. Stop when this wave's
   ready work is landed or a named blocker prevents further progress.
