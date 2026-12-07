# ModelHub native tool configuration compatibility

The ModelHub installer must not pin App-owned Computer Use or Node REPL
launchers to paths from an older desktop release. The App supplies native tools
and their runtime configuration. Removing these overrides does not itself
repair Chrome Native Messaging or macOS screen capture.

Keep the ModelHub model, proxy, signatures, credentials and rollback contract.
Fresh/explicit overwrite installations contain no native tool overrides. In
merge mode, preserve plugin choices and custom MCP servers; remove only complete
Computer Use/Node REPL blocks matching the old installer fingerprint. Unknown
keys, child tables or changed values make the block user-owned and preserved.
Do not manufacture automation tools or edit native host registration.

Replacing paths with another current path repeats the upgrade problem; leaving
all old blocks intact leaves existing users affected. App ownership plus
conservative migration is the chosen implementation approach.

- [x] Add and observe failing tests for fresh config, legacy cleanup, custom
  config preservation, idempotence, and rollback.
- [x] Remove native defaults from the golden template and package validation;
  filter legacy blocks before the existing ModelHub merge.
- [x] Update compatibility guidance with native tool setup and evidence limits.
- [x] Run the installer suite, shell syntax, typecheck, formatting and unit
  checks; review the branch and open a draft PR against this fork's main.

Execution: inline in the isolated workspace. The user requested the repair and
MR after the preceding diagnosis. No package publication or live reinstallation
is part of this change.

Verification: 167 installer tests and 1,132 frontend unit tests passed; typecheck,
formatting and shell syntax passed. The current signed CLI parsed a complete
Golden config with its catalog. Final array-table migration protection was
verified by a failing test followed by the green six-case native suite.

Review: author performed a separate diff review; a fresh reviewer could not be
started. Review identified the resource-version mismatch and array-table
preservation edge case, both corrected and checked. R30 remains unpublished.

Final R30 verification: the full run completed 149 cases before an external
interruption killed release-smoke. Re-ran release-smoke, R27/R28/R29 and the
native suite; the union covers all 167 expected cases with no missing case.
The resource pin and array-table protection are included in this final tree.
