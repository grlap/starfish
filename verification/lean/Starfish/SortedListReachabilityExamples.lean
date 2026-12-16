import Starfish.SortedListReachability
import Starfish.SortedListSearchExamples

/-! Regression witnesses for frozen-predecessor recovery and the strict
inequality in the source's equal-key/different-identity branch. -/

namespace Starfish.SortedList.CAS.ReachabilityExamples

open Examples SearchExamples

def predecessorMarked : State :=
  ⟨markHeap lastUnlinked.heap ten [], [sentinel, { ten with tag := .deleted }]⟩
def emptyAgain : State := ⟨unlinkHeap predecessorMarked.heap sentinel [], [sentinel]⟩

theorem frozen_null_history : Execution [.erase 20, .silent, .erase 10, .silent] two emptyAgain := by
  apply Execution.next (Step.mark two.heap [sentinel, ten] [] twenty 20 1 rfl rfl)
  apply Execution.next (Step.unlink lastMarked.heap [sentinel] [] ten
    { twenty with tag := .deleted } 1 rfl (by decide))
  apply Execution.next (Step.mark lastUnlinked.heap [sentinel] [] ten 10 2 rfl rfl)
  apply Execution.next (Step.unlink predecessorMarked.heap [] [] sentinel
    { ten with tag := .deleted } 2 rfl (by decide))
  exact .done emptyAgain

-- Thread 0 saved 1 -> 2. Both nodes have since been unlinked, and predecessor
-- 1 is now frozen. Its current null successor still justifies the early return.
example : ¬Reachable emptyAgain.heap (first emptyAgain.chain) 2 := by
  exact null_after_saved_edge_unreachable frozen_null_history (safe_two 20).1
    (by decide) (show two.heap 1 = some (encode ten (some 2)) by decide) rfl
    (show two.heap 2 = some (encode twenty none) by decide)
    (show emptyAgain.heap 1 = some (encode { ten with tag := .deleted } none) by decide) rfl

example : emptyAgain.heap 1 = some (encode { ten with tag := .deleted } none) := by decide

def equalSuccessor : State :=
  ⟨insertHeap lastMarked.heap ten replacement [{ twenty with tag := .deleted }],
    [sentinel, ten, replacement, { twenty with tag := .deleted }]⟩

example : PhysicalStep 2 (.insert 20) lastMarked equalSuccessor := by
  exact .insert lastMarked.heap [sentinel] [{ twenty with tag := .deleted }] ten replacement 20 2
    (by decide) rfl rfl rfl (by decide) (by decide) (by decide) (by decide)

-- Replacing `>` by `>=` in the early-return test would be wrong: the new
-- successor has the same key as the old victim, but that victim is still linked.
example : rank replacement = rank twenty ∧ replacement.id ≠ twenty.id := by decide
example : Reachable equalSuccessor.heap (some 0) twenty.id := by
  exact (reachable_iff_mem equalSuccessor.heap equalSuccessor.chain twenty.id (by decide)).mpr (by decide)

end Starfish.SortedList.CAS.ReachabilityExamples
