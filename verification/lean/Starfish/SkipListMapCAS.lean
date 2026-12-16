import Starfish.SkipListMap

/-!
# From matching words to level-zero map moves

The search may have run in an earlier state. Check the words and local key
comparisons at the attempted write. Derive the current chain window from
the heap representation and live reachability. No saved path is trusted.
-/

namespace Starfish.SkipList.Map

open Starfish.SortedList.CAS

theorem publish_cas {b s id r saved k v thread} (valid : Valid b s)
    (current : s.nodes.heap id = some r) (matched : r.next = ⟨saved, .live⟩)
    (lower : rankKey r.key < k + 1)
    (upper : ∀ j next, saved = some j → s.nodes.heap j = some next → k + 1 < rankKey next.key)
    (f : Cell) (fresh : s.nodes.heap f.id = none) (live : f.tag = .live) (key : f.key = some k) :
    ∃ t, Move b (.edit k none (some v)) s t ∧
      execute (write s.nodes.heap f.id (encode f saved))
        ⟨thread, id, ⟨saved, .live⟩, ⟨some f.id, .live⟩⟩ = (t.nodes.heap, .success) := by
  obtain ⟨xs, p, ys, chain, pid, pl, pk, tail⟩ :=
    matching_window s.nodes id _ r valid.inv.1 valid.complete current matched rfl
  have rep : Represents s.nodes.heap (xs ++ p :: ys) none := chain ▸ valid.inv.1
  have lo : rank p < k + 1 := by simpa [rank, pk] using lower
  have hi : ∀ c rest, ys = c :: rest → k + 1 < rank c := by
    intro c rest eq
    have hr := ((represents_append s.nodes.heap xs (p :: ys) none).mp rep).2.2
    rw [eq] at hr
    have ptr : saved = some c.id := by simpa [eq, first] using tail.symm
    exact upper c.id (encode c (first rest)) ptr hr.1
  let t : Snapshot := ⟨⟨insertHeap s.nodes.heap p f ys, xs ++ p :: f :: ys⟩,
    put s.slots f.id (some v)⟩
  have distinct := represents_fresh s.nodes.heap _ rep f.id fresh p (by simp)
  refine ⟨t, ?_, ?_⟩
  · simpa only [← chain] using
      Move.publish (b := b) s.nodes.heap s.slots xs ys p f k v fresh pl live key lo hi
  · simpa only [pid, tail] using insert_is_cas s.nodes.heap xs ys p f thread rep pl distinct.symm

/-- UPDATE marks the old carrier and publishes the new one in one word.
The old value is the binding just before this splice. -/
theorem pair_update_cas {s id r saved k v thread} (valid : Valid .pair s)
    (current : s.nodes.heap id = some r) (key : r.key = some k)
    (matched : r.next = ⟨saved, .live⟩)
    (f : Cell) (fresh : s.nodes.heap f.id = none) (fl : f.tag = .live) (fk : f.key = some k) :
    ∃ old t, Move .pair (.edit k (some old) (some v)) s t ∧ s.slots id = some old ∧
      execute (write s.nodes.heap f.id (encode f saved))
        ⟨thread, id, ⟨saved, .live⟩, ⟨some f.id, .updated⟩⟩ = (t.nodes.heap, .success) := by
  obtain ⟨xs, c, ys, chain, cid, cl, ck, tail⟩ :=
    matching_window s.nodes id _ r valid.inv.1 valid.complete current matched rfl
  obtain ⟨old, ho⟩ := Option.ne_none_iff_exists'.mp (valid.pair rfl id r current (by simp [key]))
  have rep : Represents s.nodes.heap (xs ++ c :: ys) none := chain ▸ valid.inv.1
  have distinct := represents_fresh s.nodes.heap _ rep f.id fresh c (by simp)
  let t : Snapshot := ⟨⟨updateHeap s.nodes.heap c f ys, xs ++ { c with tag := .updated } :: f :: ys⟩,
    put s.slots f.id (some v)⟩
  refine ⟨old, t, ?_, ho, ?_⟩
  · have oldSlot : s.slots c.id = some old := cid ▸ ho
    simpa only [← chain, oldSlot] using Move.splice (b := .pair)
      s.nodes.heap s.slots xs ys c f k v rfl fresh cl (ck.trans key) fl fk
  · simpa only [cid, tail] using update_is_cas s.nodes.heap xs ys c f thread rep cl distinct.symm

theorem pair_delete_cas {s id r saved k thread} (valid : Valid .pair s)
    (current : s.nodes.heap id = some r) (key : r.key = some k)
    (matched : r.next = ⟨saved, .live⟩) :
    ∃ old t, Move .pair (.edit k (some old) none) s t ∧ s.slots id = some old ∧
      execute s.nodes.heap ⟨thread, id, ⟨saved, .live⟩, ⟨saved, .deleted⟩⟩ =
        (t.nodes.heap, .success) := by
  obtain ⟨xs, c, ys, chain, cid, cl, ck, tail⟩ :=
    matching_window s.nodes id _ r valid.inv.1 valid.complete current matched rfl
  obtain ⟨old, ho⟩ := Option.ne_none_iff_exists'.mp (valid.pair rfl id r current (by simp [key]))
  have rep : Represents s.nodes.heap (xs ++ c :: ys) none := chain ▸ valid.inv.1
  let t : Snapshot := ⟨⟨markHeap s.nodes.heap c ys, xs ++ { c with tag := .deleted } :: ys⟩, s.slots⟩
  refine ⟨old, t, ?_, ho, ?_⟩
  · have oldSlot : s.slots c.id = some old := cid ▸ ho
    simpa only [← chain, oldSlot] using Move.mark (b := .pair)
      s.nodes.heap s.slots xs ys c k cl (ck.trans key) (by simp)
  · simpa only [cid, tail] using mark_is_cas s.nodes.heap xs ys c thread rep cl

/-- An UPDATE winner and a DELETE winner on one Pair carrier are mutually
exclusive, even across an intervening sequence of unlinks and reinsertions. -/
theorem pair_no_second_winner {s t es id r} (valid : Valid .pair s)
    (run : Run .pair s es t) (current : s.nodes.heap id = some r) (marked : r.next.tag ≠ .live)
    (a : Attempt) (address : a.address = id) (clean : a.expected.tag = .live) :
    execute t.nodes.heap a = (t.nodes.heap, .mismatch r.next) := by
  obtain ⟨_, now, _, frozen⟩ := run_preserves run valid id r current
  rw [frozen marked] at now
  exact frozen_predecessor_rejects_cas _ a r (by simpa [address] using now) marked clean

/-- A value CAS on the abstract slot. Spurious failures are idle moves. -/
def tryValue (s : Snapshot) (id expected : Nat) (new : Option Nat) : Snapshot × Bool :=
  if s.slots id = some expected then ({ s with slots := put s.slots id new }, true)
  else (s, false)

theorem entry_write {s id r k expected new} (valid : Valid .entry s)
    (current : s.nodes.heap id = some r) (key : r.key = some k) :
    let result := tryValue s id expected new
    if result.2 then
      Move .entry (.edit k (some expected) new) s result.1 ∧
      view s k = some expected ∧ view result.1 = put (view s) k new
    else result.1 = s ∧ s.slots id ≠ some expected := by
  by_cases matched : s.slots id = some expected
  · have step := Move.value (b := .entry) s id k r expected new rfl current key matched
    simpa [tryValue, matched, Applies] using And.intro step (move_refines step valid)
  · simp [tryValue, matched]

/-- The remove path exchanges with null unconditionally. A stale remover
can lose even if another allocation already carries this same key. -/
def claim (s : Snapshot) (id : Nat) : Snapshot × Option Nat :=
  ({ s with slots := put s.slots id none }, s.slots id)

theorem claim_swap {s id r k} (valid : Valid .entry s)
    (current : s.nodes.heap id = some r) (key : r.key = some k) :
    match (claim s id).2 with
    | some old => Move .entry (.edit k (some old) none) s (claim s id).1 ∧
        view s k = some old ∧ view (claim s id).1 = put (view s) k none
    | none => (claim s id).1 = s := by
  unfold claim
  cases matched : s.slots id with
  | some old =>
    have step := Move.value (b := .entry) s id k r old none rfl current key matched
    exact ⟨step, move_refines step valid⟩
  | none =>
    have unchanged : put s.slots id none = s.slots := by
      funext j
      by_cases eq : j = id <;> simp [put, eq, matched]
    simp [unchanged]

theorem entry_no_second_winner {s t es id r} (valid : Valid .entry s)
    (run : Run .entry s es t) (current : s.nodes.heap id = some r)
    (claimed : s.slots id = none) (expected : Nat) (new : Option Nat) :
    tryValue t id expected new = (t, false) ∧ (claim t id).2 = none := by
  simp [tryValue, claim, no_revival run valid current claimed]

end Starfish.SkipList.Map
