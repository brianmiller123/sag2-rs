# Progress — sagwiki-borrowings

Plan: `plans/2026-12-03-sagwiki-borrowings.md`

## 2026-12-03 — start
- Recon: prior audit delivery `fix/audit-2026-11-24` @ `680eece` is clean and merge-ready (unpushed);
  `main` @ `92bfdcd` untouched. No `mstar` engine/store. Warm worktree targets reused.
- Branches: `feat/sagwiki-borrowings` (integration) from `680eece`;
  `feat/sagwiki-a` (track A, `fix-audit-t3`), `feat/sagwiki-b` (track B, `fix-audit-t2`).
- Plan written and committed (`8db1e03`).
- Batch 1 dispatched (2 implementers, disjoint files):
  - `IndexHardening` on `feat/sagwiki-a`: A1 busy_timeout, A4 build control, A2 bm25 canary, A3 token-cache bound, A5 native-endian stats.
  - `CoreSurfaces` on `feat/sagwiki-b`: A7 cancellation+generation pin, A9 request contract, A6 docs, A8 agent skill.
- Next: merge both tracks into `feat/sagwiki-borrowings`, one QC review, PM acceptance.
