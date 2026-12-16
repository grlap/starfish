import Starfish.SkipListCleanup

/-!
# Identity paths along an equal-key run

A cached predecessor initially has a strictly smaller key. After the first
advance it may have an equal key. Its justification is then a path to the
target for as long as the target is still on this level. In particular the
path can survive the predecessor itself being detached.
-/

namespace Starfish.SkipList.Routing
open Starfish.SortedList.CAS

abbrev Directory := Nat → Option Nat

def Below (d : Directory) (k p : Nat) := rankKey (d p) < k + 1

theorem retained_path {d label s t start target}
    (step : Move d label s t) (rep : Represents s.heap s.chain none)
    (kept : target ∈ t.chain.map Cell.id) (path : Reachable s.heap start target) :
    Reachable t.heap start target := by
  cases step with
  | publish h xs ys p f fresh _ _ _ _ _ =>
    have apart := represents_fresh h _ rep f.id fresh p (by simp)
    exact insert_paths h p f ys fresh apart.symm
      ((represents_append h xs (p :: ys) none).mp rep).2.1 path
  | mark h xs ys v k vl vk =>
    exact step_paths_to_retained (.mark h xs ys v k 0 vl vk) rep kept path
  | splice h xs ys v f k fresh vl vk fl fk _ =>
    exact step_paths_to_retained (.update h xs ys v f k 0 fresh vl vk fl fk) rep kept path
  | snip h xs ys p v pl vm =>
    exact step_paths_to_retained (.unlink h xs ys p v 0 pl vm) rep kept path
  | idle => exact path

/-- A saved smaller-key predecessor may be used only after reading a clean
word. For equal keys, retain the traversal fact instead of comparing again. -/
def Cursor (d : Directory) (k target : Nat) (s : State) (p : Nat) : Prop :=
  Below d k p ∨ (p ≠ target ∧ (target ∈ s.chain.map Cell.id → Reachable s.heap (some p) target))

theorem cursor_step {d k target s t p label} (step : Move d label s t)
    (quiet : label ≠ some target) (valid : Valid d s) (cursor : Cursor d k target s p) :
    Cursor d k target t p := by
  rcases cursor with lo | ⟨ne, path⟩
  · exact .inl lo
  exact .inr ⟨ne, fun kept => retained_path step valid.represented kept
    (path (move_no_resurrection step quiet kept))⟩

/-- An unmarked outgoing link points into the represented suffix. If the
target is still linked, the suffix cannot skip it, even at equal keys. -/
theorem suffix_path {d k target s p r}
    (valid : Valid d s) (name : d target = some k) (cursor : Cursor d k target s p)
    (read : s.heap p = some r) (live : r.next.tag = .live)
    (kept : target ∈ s.chain.map Cell.id) : Reachable s.heap r.next.ptr target := by
  rcases cursor with lo | ⟨ne, path⟩
  · obtain ⟨xs, c, ys, chain, cid, _, ck, tail⟩ :=
      matching_window s p _ r valid.represented valid.live read rfl live
    have rep := ((represents_append s.heap xs (c :: ys) none).mp
      (chain ▸ valid.represented)).2.2
    rw [← tail, reachable_iff_mem _ _ _ rep]
    have small : rank c < k + 1 := by
      rw [rank, ck, valid.keys _ _ read]
      exact lo
    obtain ⟨v, hv, vid⟩ := List.mem_map.mp kept
    have vk := chain_key valid hv
    rw [vid, name] at vk
    have vr : rank v = k + 1 := by simp [rank, rankKey, vk]
    rw [chain, List.mem_append, List.mem_cons] at hv
    rcases hv with before | eq | after
    · have le := (List.pairwise_append.mp (show PhysicalOrder (xs ++ c :: ys)
        from chain ▸ valid.sorted)).2.2 v before c (by simp)
      omega
    · subst v
      omega
    · exact List.mem_map.mpr ⟨v, after, vid⟩
  · cases path kept with
    | here => contradiction
    | next hr rest =>
      rw [read] at hr
      cases hr
      exact rest

/-- Facts captured on a clean load or a failed CAS that returned a clean
actual word. They are stable until the later key comparison. -/
def Ahead (d : Directory) (k target : Nat) (s : State) (ptr : Option Nat) : Prop :=
  target ∈ s.chain.map Cell.id →
    Reachable s.heap ptr target ∧ ∃ id, ptr = some id ∧ rankKey (d id) ≤ k + 1

theorem observe {d k target s p r}
    (valid : Valid d s) (name : d target = some k) (cursor : Cursor d k target s p)
    (read : s.heap p = some r) (live : r.next.tag = .live) :
    Ahead d k target s r.next.ptr := by
  intro kept
  have path := suffix_path valid name cursor read live kept
  refine ⟨path, ?_⟩
  obtain ⟨xs, c, ys, chain, _, _, _, tail⟩ :=
    matching_window s p _ r valid.represented valid.live read rfl live
  have rep := ((represents_append s.heap xs (c :: ys) none).mp
    (chain ▸ valid.represented)).2.2
  rw [← tail, reachable_iff_mem _ _ _ rep] at path
  obtain ⟨v, hv, vid⟩ := List.mem_map.mp path
  have vk := chain_key valid (c := v) (by rw [chain]; simp [hv])
  rw [vid, name] at vk
  have vr : rank v = k + 1 := by simp [rank, rankKey, vk]
  cases ys with
  | nil => contradiction
  | cons a more =>
    refine ⟨a.id, tail.symm, ?_⟩
    rw [← chain_key valid (c := a) (by rw [chain]; simp), ← vr]
    rcases List.mem_cons.mp hv with eq | rest
    · subst v
      exact Nat.le_refl _
    have sorted : PhysicalOrder (xs ++ c :: a :: more) := chain ▸ valid.sorted
    exact (List.pairwise_cons.mp (List.pairwise_cons.mp
      (List.pairwise_append.mp sorted).2.1).2).1 v rest

theorem ahead_step {d k target s t ptr label} (step : Move d label s t)
    (quiet : label ≠ some target) (valid : Valid d s) (old : Ahead d k target s ptr) :
    Ahead d k target t ptr := by
  intro kept
  obtain ⟨path, bounds⟩ := old (move_no_resurrection step quiet kept)
  exact ⟨retained_path step valid.represented kept path, bounds⟩

/-- Reasons 5 and 6 in unlink_at_level. If the live predecessor already points
to the victim's frozen successor, continued victim membership would give
a path from that successor back to the victim in an acyclic suffix. -/
theorem replacement_absent {d k target s p r v}
    (valid : Valid d s) (name : d target = some k) (cursor : Cursor d k target s p)
    (read : s.heap p = some r) (live : r.next.tag = .live)
    (victim : s.heap target = some v) (same : r.next.ptr = v.next.ptr) :
    target ∉ s.chain.map Cell.id := by
  intro kept
  have path := suffix_path valid name cursor read live kept
  obtain ⟨c, hc, cid⟩ := List.mem_map.mp kept
  obtain ⟨xs, ys, chain⟩ := List.append_of_mem hc
  have rep : Represents s.heap (xs ++ c :: ys) none := chain ▸ valid.represented
  have records := ((represents_append s.heap xs (c :: ys) none).mp rep).2
  have hr := records.1
  rw [cid, victim] at hr
  cases hr
  rw [same, show (encode c (first ys)).next.ptr = first ys from rfl,
    reachable_iff_mem _ _ _ records.2] at path
  obtain ⟨other, ho, oid⟩ := List.mem_map.mp path
  exact represents_focus _ xs ys c rep other (by simp [ho]) (oid.trans cid.symm)

end Starfish.SkipList.Routing
