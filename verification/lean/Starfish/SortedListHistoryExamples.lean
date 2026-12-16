import Starfish.SortedListSearchCoverage
import Starfish.SortedListSearchExamples

/-! Lookup witnesses can precede return: both schedules below end in a state
whose membership disagrees with the already chosen result. -/

namespace Starfish.SortedList.CAS.HistoryExamples

open Examples SearchExamples

theorem hit_then_delete : SearchRun 20 0 two .start lastUnlinked (.found 1 (some 2)) := by
  apply SearchRun.next (SearchMove.tick (s := two) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := two) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := two) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.tick (s := two) (by rfl) (Or.inl rfl))
  apply SearchRun.next (SearchMove.interference
    (PhysicalStep.other (Step.mark two.heap [sentinel, ten] [] twenty 20 1 rfl rfl)
      (by intro key; simp)))
  apply SearchRun.next (SearchMove.interference
    (PhysicalStep.other (Step.unlink lastMarked.heap [sentinel] [] ten
      { twenty with tag := .deleted } 1 rfl (by decide)) (by intro key; simp)))
  exact .done lastUnlinked (.found 1 (some 2))

example : 20 ∉ visible lastUnlinked.chain := by decide

example : ∃ states, ObservedSearch 20 0 states two .start lastUnlinked (.found 1 (some 2)) ∧
    ∃ state ∈ states, 20 ∈ visible state.chain := by
  obtain ⟨states, run⟩ := searchRun_observe hit_then_delete
  exact ⟨states, run, search_presence_witness run (safe_two 20)
    (show lastUnlinked.heap 2 = some (encode { twenty with tag := .deleted } none) by decide) rfl⟩

def reinserted : State :=
  ⟨insertHeap lastUnlinked.heap ten replacement [], [sentinel, ten, replacement]⟩

theorem miss_then_insert : SearchRun 20 0 two .start reinserted (.found 1 none) := by
  apply searchRun_append recheck_interleaving
  apply SearchRun.next (SearchMove.interference
    (PhysicalStep.insert lastUnlinked.heap [sentinel] [] ten replacement 20 2
      (by decide) rfl rfl rfl (by decide) (by decide) (by decide) (by decide)))
  exact .done reinserted (.found 1 none)

example : 20 ∈ visible reinserted.chain := by decide

example : ∃ states, ObservedSearch 20 0 states two .start reinserted (.found 1 none) ∧
    ∃ state ∈ states, 20 ∉ visible state.chain := by
  obtain ⟨states, run⟩ := searchRun_observe miss_then_insert
  exact ⟨states, run, search_absence_witness run (safe_two 20)
    (physicalExecution_heapOrder two_physical initial_invariant.1 initial_closed initial_heapOrder
      (by simp [initial, PhysicalOrder])) (Or.inl rfl)⟩

end Starfish.SortedList.CAS.HistoryExamples
