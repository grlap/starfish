import Starfish.SkipListRouting

/-!
# Checked unlink observations

The fast absence probe accepts only a live predecessor strictly below the target
and a null or strictly greater successor. Equal-key routing runs are deliberately
not absence certificates. The probe is first checked on a consistent heap, then
temporal lemmas justify separate predecessor-word and successor-key loads under
quiescent interference. The complete recovery loop is not modeled here.
Successful bypass CAS is handled separately by `successful_snip`.
-/

namespace Starfish.SkipList.Routing

open Starfish.SortedList.CAS

def absenceProbe (h : Heap) (pred key : Nat) : Bool :=
  match h pred with
  | none => false
  | some p =>
    if p.next.tag != .live then false
    else if rankKey p.key ≥ key + 1 then false
    else match p.next.ptr with
      | none => true
      | some curr => match h curr with
        | none => false
        | some c => decide (key + 1 < rankKey c.key)

theorem chain_key {directory s c} (valid : Valid directory s) (member : c ∈ s.chain) :
    c.key = directory c.id := by
  obtain ⟨before, after, chain⟩ := List.append_of_mem member
  exact valid.keys c.id (encode c (first after))
    ((represents_append s.heap before (c :: after) none).mp (chain ▸ valid.represented)).2.1

theorem absence_probe_sound {directory s pred target key}
    (valid : Valid directory s) (targetKey : directory target = some key)
    (accepted : absenceProbe s.heap pred key = true) : target ∉ s.chain.map Cell.id := by
  unfold absenceProbe at accepted
  split at accepted
  · contradiction
  next p hp =>
    split at accepted
    · contradiction
    next notMarked =>
      have live : p.next.tag = .live := by simpa using notMarked
      split at accepted
      · contradiction
      next below =>
        have lower : rankKey p.key < key + 1 := by omega
        obtain ⟨before, cell, after, chain, cid, cl, ck, tail⟩ :=
          matching_window s pred p.next p valid.represented valid.live hp rfl live
        have sorted := valid.sorted
        rw [chain] at sorted
        have prefixBound : ∀ c ∈ before ++ [cell], rank c < key + 1 := by
          intro c hc
          have cellLower : rank cell < key + 1 := by simpa [rank, ck] using lower
          rcases List.mem_append.mp hc with hc | hc
          · have le := (List.pairwise_append.mp sorted).2.2 c hc cell (by simp)
            omega
          · simpa only [List.mem_singleton.mp hc] using cellLower
        have suffixBound : ∀ c ∈ after, key + 1 < rank c := by
          split at accepted
          · next null =>
              cases after with
              | nil => simp
              | cons c cs => simp [first, null] at tail
          · next curr ptr =>
              split at accepted
              · contradiction
              next record hr =>
                have greater : key + 1 < rankKey record.key := by simpa using accepted
                cases after with
                | nil => simp [first, ptr] at tail
                | cons c cs =>
                  have ci : c.id = curr := by simpa [first, ptr] using tail
                  have rep := ((represents_append s.heap before (cell :: c :: cs) none).mp
                    (chain ▸ valid.represented)).2.2.1
                  rw [ci, hr] at rep
                  have eq := Option.some.inj rep
                  have cGreater : key + 1 < rank c := by
                    have ck : record.key = c.key := congrArg Record.key eq
                    simpa only [rank, ← ck] using greater
                  intro other hm
                  rcases List.mem_cons.mp hm with rfl | hm
                  · exact cGreater
                  · have le := (List.pairwise_cons.mp
                      (List.pairwise_cons.mp (List.pairwise_append.mp sorted).2.1).2).1 other hm
                    omega
        intro member
        obtain ⟨c, hc, id⟩ := List.mem_map.mp member
        have keyEq := chain_key valid hc
        rw [id, targetKey] at keyEq
        have targetRank : rank c = key + 1 := by simp [rank, rankKey, keyEq]
        rw [chain] at hc
        have cases : c ∈ before ++ [cell] ∨ c ∈ after := by simpa [or_assoc] using hc
        rcases cases with left | right
        · have lt := prefixBound c left; omega
        · have gt := suffixBound c right; omega

inductive QuietRun (directory : Nat → Option Nat) (target : Nat) : State → State → Prop where
  | done (s) : QuietRun directory target s s
  | next {s mid last label} (move : Move directory label s mid) (quiet : label ≠ some target)
      (rest : QuietRun directory target mid last) : QuietRun directory target s last

theorem quiet_run_trans {directory target s mid last}
    (left : QuietRun directory target s mid) (right : QuietRun directory target mid last) :
    QuietRun directory target s last := by
  induction left with
  | done => exact right
  | next move quiet rest ih => exact .next move quiet (ih right)

theorem quiet_run_valid {directory target s last} (run : QuietRun directory target s last)
    (valid : Valid directory s) : Valid directory last := by
  induction run with
  | done => exact valid
  | next move quiet rest ih => exact ih (move_valid move valid)

theorem quiet_run_preserves {directory target s last} (run : QuietRun directory target s last)
    (valid : Valid directory s) : Preserves s.heap last.heap := by
  induction run with
  | done => exact preserves_refl _
  | next move quiet rest ih =>
    exact preserves_trans (move_preserves move valid.represented) (ih (move_valid move valid))

theorem quiet_run_absent {directory target s last} (run : QuietRun directory target s last)
    (absent : target ∉ s.chain.map Cell.id) : target ∉ last.chain.map Cell.id := by
  induction run with
  | done => exact absent
  | next move quiet rest ih => exact ih (fun hm => absent (move_no_resurrection move quiet hm))

/-- A marked successor read before interference is still the same word when
the bypass CAS executes. Detached records are retained by this model. -/
theorem saved_marked_word {directory target s last id r}
    (run : QuietRun directory target s last) (valid : Valid directory s)
    (observed : s.heap id = some r) (marked : r.next.tag ≠ .live) : last.heap id = some r := by
  obtain ⟨next, hr, _, frozen⟩ := quiet_run_preserves run valid id r observed
  simpa only [frozen marked] using hr

/-- The null test can return after arbitrary interference, not only in the
snapshot where it loaded the predecessor. The clean/below checks stay required. -/
theorem delayed_null_absent {directory target key s last pred p}
    (run : QuietRun directory target s last) (valid : Valid directory s)
    (targetKey : directory target = some key) (observed : s.heap pred = some p)
    (live : p.next.tag = .live) (below : rankKey p.key < key + 1)
    (null : p.next.ptr = none) : target ∉ last.chain.map Cell.id := by
  apply quiet_run_absent run
  apply absence_probe_sound valid targetKey (pred := pred)
  simp [absenceProbe, observed, live, null, show ¬rankKey p.key ≥ key + 1 by omega]

/-- The predecessor word and successor key need not be loaded atomically.
The successor was allocated in the earlier represented chain and keys persist,
so its later key read justifies the earlier probe; quiescence preserves absence.
The predecessor itself may have been marked/unlinked between those reads. -/
theorem delayed_greater_absent {directory target key s last pred p curr c}
    (run : QuietRun directory target s last) (valid : Valid directory s)
    (targetKey : directory target = some key) (observed : s.heap pred = some p)
    (live : p.next.tag = .live) (below : rankKey p.key < key + 1)
    (successor : p.next.ptr = some curr) (laterRead : last.heap curr = some c)
    (greater : key + 1 < rankKey c.key) : target ∉ last.chain.map Cell.id := by
  obtain ⟨before, cell, after, chain, _, _, _, tail⟩ :=
    matching_window s pred p.next p valid.represented valid.live observed rfl live
  have allocated : ∃ old, s.heap curr = some old := by
    have rep := ((represents_append s.heap before (cell :: after) none).mp
      (chain ▸ valid.represented)).2.2
    have available := represented_first_allocated s.heap after rep
    rw [tail, successor] at available
    exact available curr rfl
  obtain ⟨old, ho⟩ := allocated
  obtain ⟨now, hn, sameKey, _⟩ := quiet_run_preserves run valid curr old ho
  have eq := Option.some.inj (hn.symm.trans laterRead)
  subst now
  apply quiet_run_absent run
  apply absence_probe_sound valid targetKey (pred := pred)
  have oldGreater : key + 1 < rankKey old.key := by simpa [sameKey] using greater
  simp [absenceProbe, observed, live, successor, ho, oldGreater,
    show ¬rankKey p.key ≥ key + 1 by omega]

end Starfish.SkipList.Routing
