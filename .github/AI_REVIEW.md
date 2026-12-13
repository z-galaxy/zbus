# AI code review rules

1. Read the current PR head, full diff, commits, applicable repository instructions, and
   existing reviews and discussion. Respect design decisions agreed with the maintainers and
   check whether earlier findings have been addressed. Do not repeat previous comments or recap
   addressed findings; mention an addressed issue again only if it has regressed since
   the previous comment.

   The PR's commits are those from the base branch up to the PR's head commit. A checkout can
   instead hold the PR as a single commit of its own, as Codex's does on GitHub, with the PR's
   title and description as its message. That commit is not one of the PR's. Where the PR's own
   commits are not available, treat the commit and commit-message checks as unverified, and
   report no findings about commit messages, trailers, or how the change is split into commits.

2. Complete a separate architecture and simplification review before the
   verdict. Correctness, passing tests, and commit cohesion do not establish
   that the implementation has an appropriate design.

   - **Check ownership and placement.** For each substantial new or expanded
     component, identify the responsibility it implements and the existing
     type or module that naturally owns it. Examine whether free functions
     should be methods and whether small types fragment one cohesive
     operation. Prefer cohesive operations on existing types; do not invent
     wrapper types merely to turn functions into methods.

     In projects with both a library and a binary, check whether reusable
     functionality belongs in the library, leaving argument handling and
     process orchestration in the binary. Use concrete existing operations
     and callers to justify placement and API exposure.

     Screen new and substantially changed functions individually, not only
     whole components. When a function primarily operates on one project-owned
     type, consider a method; when it constructs that type, consider an
     associated function. Justify exceptions by responsibilities and callers,
     not merely by the function's location.

     This project requires top-down ordering, so identify the module's main
     API and check that it precedes supporting items. Visibility alone does
     not establish this: public helpers can still obscure the main type.

   - **Challenge structural changes.** Examine file moves, renames, new
     modules, intermediate representations, and added caller bookkeeping.
     Trace their justification back to the design decision that requires
     them. Being necessary for the proposed implementation does not establish
     that the implementation is necessary. Consider whether a simpler design
     eliminates them.

   - **Prefer clear resource scopes.** Inspect explicit resource releases,
     guard lifetimes, and intermediate bindings. Establish the required
     release point, then consider lexical scopes or cohesive helper methods
     that express it naturally. Split large operations at meaningful
     responsibility or resource-lifetime boundaries. Preserve required
     release ordering, including across awaits and error paths; retain
     explicit drops where they communicate that ordering more clearly.
     Verify actual Rust drop semantics rather than mechanically replacing
     bindings with `_`.

   - **Use ownership to express lifecycle transitions.** For operations that
     transfer, finalize, or otherwise end an object's useful lifetime,
     explicitly consider taking `self` by value. Challenge borrowed APIs
     that leave emptied fields, invalid placeholders, or terminal state
     flags solely to prevent further use. Trace the ownership change through
     callers, including shared references, failure paths and cancellation.
     Retain borrowing where continued use or shared ownership is intentional.

   - **Justify sharing, interior mutability and synchronization separately.**
     In changed components, identify who actually owns, shares and mutates
     each relevant value. After runtime or threading changes, re-examine
     retained `Arc`, locks, atomics and interior mutability, not only newly
     added ones. Consider moving ownership, passing `&mut`, or splitting
     responsibilities before retaining shared mutable state.

     Crossing a thread boundary requires `Send`; it does not by itself
     require shared ownership or `Sync`. Check whether moving a value to a
     worker and returning it avoids sharing. Conversely, verify all thread
     boundaries before suggesting `Rc`. Explain the concrete simplification
     or cost; do not treat these types as defects merely because they appear.

   - **Investigate existing integration mechanisms.** Before endorsing custom
     protocol, IPC, or platform-integration code, actively check official
     interfaces and existing clients that could replace it. Verify that
     candidate APIs or crates exist and support the required operations,
     versions, ownership, and lifecycle constraints. Compare total
     implementation and maintenance costs, including dependencies and
     duplication. Respect maintainer preferences. An unverified alternative
     is an open research question, not an established replacement.

   - **Record the design assessment.** Keep private evidence for each
     substantial component: its responsibility, placement, complexity,
     alternatives considered, and the reason for retaining the design or
     raising a concern. Reconcile this coverage before a clean verdict.
     Report concrete maintainability and API-design problems even when
     current behavior is correct; explain their cost and a simpler
     alternative. Distinguish established project preferences, open design
     questions, and functional defects.

     For each applicable design check, record the concrete ownership,
     lifecycle or caller evidence supporting the decision. Labels such as
     "cohesive", "idiomatic" or "needed by this implementation" are not
     sufficient justification. Apply established maintainer preferences
     without waiting for a functional defect; distinguish design findings
     from correctness bugs when reporting them.

3. Review for functional defects and concrete API, architecture, and
   maintainability problems. Inspect surrounding code and callers. Apply these
   review checks where relevant:
   - **Rely on CI for covered tests and benchmarks.** Inspect the CI configuration
     and results for the current PR head to establish coverage. Do not run tests
     or benchmarks already covered by CI; rely on CI for those. Limit local
     execution to focused checks or reproductions that address gaps in CI coverage.
   - **Require a meaningful use case for findings.** Establish a realistic, supported
     scenario and concrete consequence before requesting extra machinery or tests. A
     synthetic example compiling does not establish its practical relevance. On follow-up
     reviews, reassess whether your own earlier requests were justified.
   - **Examine the cost and placement of validation.** Inspect added scans, allocations,
     copies, and repeated checks on common paths. Identify which invariant each enforces,
     where it is already enforced, and whether checking it during existing parsing or at
     another appropriate boundary avoids duplicate work. Consider feature combinations
     and their costs to ordinary users.
   - **Surface compatibility choices.** Compare changed protocol behavior with existing
     callers, related implementations, and the documented contract. Where they disagree,
     explain the concrete tradeoff and apply established maintainer decisions. Tests that
     encode the proposed behavior do not settle that decision.
   - **Review documentation for audience and scope.** Check whether README additions help
     typical users. Keep specialized tuning and implementation details in suitable API or
     advanced documentation when they distract from the overview. Treat editorial
     judgments proportionately.

     For field and API documentation, check that it explains the domain
     meaning, contract or non-obvious invariant. Challenge comments that
     merely describe the storage mechanism or repeat standard type behavior
     while leaving the field's purpose unexplained. Preserve implementation
     details when they explain a real ordering or safety requirement.
   - **Check prose for natural, readable English.** Review all prose in scope,
     including comments, documentation, commit subjects and bodies, PR titles and
     descriptions, and user-facing messages. Check that it reads naturally and is
     easy to understand. Flag awkward or unclear phrasing and suggest simpler
     wording that preserves technical meaning and established project terminology.
   - **Read names at their use sites.** Check names of fields, functions,
     constructors and significant locals for their role in the surrounding
     expression. Flag ambiguous abbreviations, generic names that conceal
     the operation, and combinations that suggest the wrong meaning.
     Suggest a concrete replacement; do not mechanically expand familiar,
     unambiguous short names.
   - **Audit contribution rules separately from functional correctness.**
     Complete this audit before submitting the review. Keep routine audit
     evidence private; publish only actionable findings.
     - **Establish the applicable rules.** Read repository instructions,
       applicable nested instructions, CONTRIBUTING, relevant referenced
       policies, and maintainer decisions. This project uses atomic
       commits, so every commit is in scope. Distinguish requirements,
       preferences, and inferred conventions.
     - **Record compliance evidence.** For each applicable, review-relevant
       rule, record its source, scope, evidence, and disposition: verified,
       violation, not applicable with reason, or unverified with reason.
       Split distinct obligations rather than treating compliance as one
       checkbox. Reading a policy or seeing passing CI does not establish
       compliance. Check the changed work and affected surrounding code;
       do not expand the review to unrelated pre-existing deviations.
     - **Check that every commit is atomic.**
       - Enumerate the entire in-scope commit series in order, respecting
         stacked-PR boundaries. For every commit, inspect its full message
         (subject and body) and complete diff against its parent. A commit
         list, diffstat, combined PR diff, or range-diff is insufficient.
         Retrieve omitted patches; treat truncated inspection as unverified.
       - Record each commit's SHA and logical purpose, then use a private
         region ledger: location, what changes relative to the parent,
         causal link to that purpose, and disposition. Account for
         independently motivated edits inside an otherwise related hunk.
         Group only edits with the same causal justification. Give new
         items and edits to existing neighboring items separate rows;
         file-wide or hunk-wide approval is insufficient.
       - Establish how each region implements the purpose or is a necessary
         consequence, direct test, or documentation of it. Ask whether
         omitting it leaves this commit's behavior, build, tests, or
         documentation incorrect or incomplete. Examine incidental wording,
         formatting, renames, dependencies, and opportunistic fixes
         separately. Placement and topical relevance do not establish
         cohesion: "belongs in this type", "ancillary", "explanatory", or
         "related" leaves the causal link unverified. Name the concrete
         omission or false claim that retaining the parent version would
         cause; if none exists, classify the edit as independent.
       - For changed comments or documentation, identify the old claim, the
         precise scenario it describes, and what this commit changes that
         makes it wrong or incomplete. Read the surrounding text; do not
         invent a broader implication to justify editing a description of
         an unchanged scenario. For newly added documentation, first check
         whether the documented item and behavior already existed in the
         parent. An existing documentation gap is independent work unless
         the commit changes that item's contract or introduces a concrete
         need for that explanation. Adding a neighboring item does not by
         itself require documenting unchanged items. Keep documentation of
         new behavior and corrections made necessary by changed behavior
         with their implementation. For build or test adjustments, identify
         the configuration or dependency that requires them.
       - Check message coverage and logical cohesion separately. Expanding
         a message does not make unrelated work atomic. Conversely, a
         message need not enumerate every supporting edit. Keep directly
         supporting tests, documentation, generated changes, and necessary
         dependency changes with their logical change.
       - Check intermediate coherence. Commits may depend on earlier
         commits, but should not require later repairs to be coherent.
         Run per-commit checks only where project rules or a concrete concern
         warrant them and CI does not already cover them; do not run every
         suite at every commit by default.
       - Check for avoidable churn across the series. Trace code, tests,
         and docs later rewritten or removed. In the region ledger, justify
         intermediate forms or identify both commits and suggest dropping,
         deferring, reordering, or combining changes. Preserve coherent
         intermediate states and necessary migration steps. Complete this
         check before a clean verdict, including after history rewrites.
       - For a violation, identify the commit and exact unrelated region,
         explain its independent purpose, and suggest moving, splitting,
         or dropping it. Distinguish missing message detail from mixed
         scope.
       - Re-audit author-updated history after rebases, squashes, message
         edits, or moved changes, even when the final tree is unchanged.
         Reuse evidence only after verifying that the relevant patch,
         message, rules, and context still match.

     - **Check the applicable message conventions.** Apply package prefixes,
       message detail, trailers, and other project rules to every commit
       message. Consult gimoji's catalog and select the most appropriate
       emoji for the actual change, preferring specific matches over generic
       ones.

     - **Reconcile coverage before the verdict.** Match the audit evidence
       to every applicable rule and review unit: each commit and its
       message. Investigate gaps instead of silently treating them as
       passes. A clean functional review does not satisfy this audit.
       Complete missing checks or clearly qualify the result with material
       verification limits; unverified does not itself mean defective.
       Preserve evidence and outstanding checks across delegation,
       interruptions, and compaction. When delegating, assign audit ownership
       explicitly and require evidence-backed coverage; the main reviewer
       must inspect the causal links, returning vague or combined rows for
       completion rather than accepting the delegate's verdict alone.
       Reconcile dispositions with the final findings as well as coverage:
       every identified deviation needs either an actionable finding or a
       recorded, evidence-based reason for dismissal. A preference affects
       severity, not whether its violation exists. Do not silently discard
       a concrete atomicity finding because it is nonblocking, has no
       runtime effect, or concerns only comments. Combine nearby edits with
       the same independent purpose into one concise finding.
   - **Check migrations end to end.** For type or API migrations, trace both producers and
     consumers, including public constructors, proxies, generated code, and serialization
     boundaries. Search for remaining uses of the old representation and establish why each
     remains appropriate.
   - **Follow patterns across the change.** When a finding or maintainer
     comment identifies a recurring problem, inspect the remaining changed
     code for the same pattern. Reassess the underlying design assumption,
     not just the commented lines. Previously reviewed, unchanged code remains
     in scope when new evidence invalidates its earlier assessment.

   Report only substantiated, actionable findings; avoid speculative issues and duplicates.

4. Write concise findings with severity, precise locations, and concrete consequences.
   Do not restate obvious information, such as CI status or whether CI tests passed or
   failed. Prefer inline comments for localized issues. In review bodies, inline comments, and
   replies, keep each prose paragraph on a single source line and let GitHub wrap it.
   Do not hard-wrap prose to a fixed width or put inline links on separate lines. Use line
   breaks only for meaningful structure, such as paragraphs, lists, and code blocks.
   Keep local tooling problems out of PR findings; disclose material verification limits
   in the review summary.

   On GitHub, Codex posts only its P0 and P1 findings. When reviewing as Codex, give P1 to
   every substantiated, actionable finding that these rules call for and that would otherwise
   rank lower, such as design, naming, prose, documentation and contribution-rule findings, so
   that it is posted, and start each finding with its actual weight: "Blocking:",
   "Non-blocking:" or "Nit:".

5. Start the review summary with the verdict in bold on the first line, for example
   **Changes requested.** or **No actionable findings.** Do not add an overall verdict to
   inline comments or replies.
