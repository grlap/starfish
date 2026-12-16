import Starfish.SortedListSearch
import Starfish.SortedListCASExamples

/-! Kernel-checked schedules exercise the actual traversal tick function,
including interference between the first mark load and its recheck. -/

namespace Starfish.SortedList.CAS.SearchExamples

open Examples

def driveSearch : Nat → Heap → Nat → Nat → SearchPC → Heap × SearchPC
  | 0, h, _, _, pc => (h, pc)
  | fuel + 1, h, key, thread, pc =>
    let next := searchTick h key thread pc
    driveSearch fuel next.1 key thread next.2

example : (driveSearch 8 startHeap 20 0 .start).2 = .found 1 (some 2) := by decide
example : (driveSearch 8 startHeap 21 0 .start).2 = .found 2 (some 3) := by decide
example : (driveSearch 8 startHeap 40 0 .start).2 = .found 3 none := by decide

-- A candidate may be deleted between its first live load and the recheck.
example : (searchTick startHeap 20 0 (.inspect 1 (some 2))).2 = .recheck 1 2 := by decide
example : (searchTick markedHeap 20 0 (.recheck 1 2)).2 = .start := by decide

-- The restarted search helps remove the marked node and returns key 30.
example : (driveSearch 12 markedHeap 20 0 .start).2 = .found 1 (some 3) := by decide
example : Represents (driveSearch 12 markedHeap 20 0 .start).1
    [sentinel, ten, thirty] none := by decide

-- Interference changes the predecessor after the helper saves its successor.
example : (searchTick interveningHeap 20 0 (.help 1 2 ⟨some 3, .deleted⟩)).2 = .start := by decide
example : (driveSearch 12 interveningHeap 20 0 .start).2 = .found 4 (some 3) := by decide

-- UPDATE is helped by following its replacement, not the old successor.
example : (driveSearch 12 updatedHeap 20 0 .start).2 = .found 1 (some 5) := by decide

theorem two_physical : PhysicalExecution [.insert 10, .insert 20] initial two := by
  apply PhysicalExecution.next (PhysicalStep.insert initial.heap [] [] sentinel ten 10 0
    (by decide) rfl rfl rfl (by decide) (by decide) (by decide) (by decide))
  apply PhysicalExecution.next (PhysicalStep.insert one.heap [sentinel] [] ten twenty 20 1
    (by decide) rfl rfl rfl (by decide) (by decide) (by decide) (by decide))
  exact .done two

theorem safe_two (key : Nat) : SafeSearch two key .start := by
  have h := physicalExecution_from_empty two_physical
  have run := physicalExecution_forget two_physical
  exact ⟨h.1, h.2.1, execution_closed run initial_invariant.1 initial_closed,
    execution_sentinel run initial_sentinel, h.2.2.1, trivial⟩

def lastMarked : State :=
  ⟨markHeap two.heap twenty [], [sentinel, ten, { twenty with tag := .deleted }]⟩

def lastUnlinked : State := ⟨unlinkHeap lastMarked.heap ten [], [sentinel, ten]⟩

/-- A proof of an entire interleaving, not just final-state evaluation: the
other thread deletes key 20 during this thread's recheck window. -/
theorem recheck_interleaving : SearchRun 20 0 two .start lastUnlinked (.found 1 none) := by
  apply SearchRun.next (SearchMove.tick (s := two) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := two) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := two) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.interference
    (PhysicalStep.other (Step.mark two.heap [sentinel, ten] [] twenty 20 1 rfl rfl)
      (by intro key; simp)))
  apply SearchRun.next (SearchMove.tick (s := lastMarked) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := lastMarked) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := lastMarked) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := lastMarked) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := lastMarked) (next := lastUnlinked) (by rfl)
    (Or.inr (PhysicalStep.other (Step.unlink lastMarked.heap [sentinel] [] ten
      { twenty with tag := .deleted } 0 rfl (by decide)) (by intro key; simp))))
  apply SearchRun.next (SearchMove.tick (s := lastUnlinked) (by rfl) (Or.inl rfl))
  exact .done lastUnlinked (.found 1 none)

example : SafeSearch lastUnlinked 20 (.found 1 none) :=
  search_run_safe recheck_interleaving (safe_two 20)

example : ∃ next, PhysicalStep 0 (.insert 20) lastUnlinked next ∧ Invariant next ∧
    execute (write lastUnlinked.heap replacement.id (encode replacement none))
      ⟨0, 1, ⟨none, .live⟩, ⟨some replacement.id, .live⟩⟩ = (next.heap, .success) := by
  exact found_insert_safe lastUnlinked 20 0 1 none replacement
    (search_run_safe recheck_interleaving (safe_two 20))
    (by intro id r hi; contradiction) (by decide) rfl rfl
    (by intro r hr; have eq : r = encode ten none := Option.some.inj hr.symm
        subst r; rfl)

end Starfish.SortedList.CAS.SearchExamples
