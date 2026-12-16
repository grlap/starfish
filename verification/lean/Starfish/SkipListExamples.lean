import Starfish.SkipListTower
import Starfish.SkipListLevels
import Starfish.SortedListCASExamples

/-!
Executable adversarial schedules, with witnesses in the transition relations.
The tower schedule allows an upper publication after logical deletion and even
after level-0 unlinking. The heap examples are per-level projections, not full
Rust executions or a cross-level traversal refinement.
-/

namespace Starfish.SkipList.Examples

def published : Tower := { linked := setLevel (fun level => level == 0) 1 true }
def deleted : Tower := { published with marked := setLevel published.marked 0 true }
def pending := notifyTower deleted
def bottomGone : Tower := { pending with linked := setLevel pending.linked 0 false }
def latePublish : Tower := { bottomGone with linked := setLevel bottomGone.linked 2 true }
def finished := finishTower latePublish
def markedTwo : Tower := { finished with marked := setLevel finished.marked 2 true }
def snippedTwo : Tower := { markedTwo with linked := setLevel markedTwo.linked 2 false }
def markedOne : Tower := { snippedTwo with marked := setLevel snippedTwo.marked 1 true }
def detached : Tower := { markedOne with linked := setLevel markedOne.linked 1 false }
def retired : Tower := { detached with tickets := [], retirements := 1 }

theorem deletion_during_linking : TowerRun 3 {} retired := by
  apply TowerRun.next (TowerStep.publish {} 1 (by decide) (by decide) rfl rfl)
  apply TowerRun.next (TowerStep.markZero published rfl)
  apply TowerRun.next (TowerStep.notify deleted rfl rfl)
  apply TowerRun.next (TowerStep.snip pending 0 (by decide) rfl)
  apply TowerRun.next (TowerStep.publish bottomGone 2 (by decide) (by decide) rfl rfl)
  apply TowerRun.next (TowerStep.finish latePublish rfl)
  apply TowerRun.next (TowerStep.markUpper finished .inserter 2 (by decide) (by decide) (by decide))
  apply TowerRun.next (TowerStep.snip markedTwo 2 (by decide) rfl)
  apply TowerRun.next (TowerStep.markUpper snippedTwo .inserter 1 (by decide) (by decide) (by decide))
  apply TowerRun.next (TowerStep.snip markedOne 1 (by decide) rfl)
  apply TowerRun.next (TowerStep.retire detached .inserter [] rfl ?_)
  · exact TowerRun.done retired
  · intro level bounds
    simp [detached, markedOne, snippedTwo, markedTwo, finished, finishTower,
      latePublish, bottomGone, pending, notifyTower, deleted, published, setLevel]
    omega

example : latePublish.marked 0 = true ∧ latePublish.linked 0 = false ∧
    latePublish.linked 2 = true ∧ latePublish.tickets = [] := by decide

example : finished.tickets = [.inserter] ∧ retired.retirements = 1 := by decide

-- The deleter can pause after the logical mark but before its fetch_or.
-- An aborted builder still reports completion; absent upper slots stay absent.
def partialDeleted : Tower := { marked := setLevel (fun _ => false) 0 true }
def partialFinished := finishTower partialDeleted
def resumedNotifier := notifyTower partialFinished

theorem paused_notifier_partial_tower : TowerRun 3 {} resumedNotifier := by
  apply TowerRun.next (TowerStep.markZero {} rfl)
  apply TowerRun.next (TowerStep.finish partialDeleted rfl)
  apply TowerRun.next (TowerStep.notify partialFinished rfl rfl)
  exact TowerRun.done resumedNotifier

example : partialFinished.tickets = [] ∧ resumedNotifier.tickets = [.deleter] ∧
    resumedNotifier.linked 1 = false ∧ resumedNotifier.linked 2 = false := by decide

open Starfish.SortedList.CAS
open Starfish.SortedList.CAS.Examples

def bottom : State := ⟨materialize [sentinel, thirty], [sentinel, thirty]⟩
def upper : State := ⟨materialize [sentinel, twenty, thirty], [sentinel, twenty, thirty]⟩
def twoLevels : Levels := fun level => if level = 0 then bottom else upper

theorem level_zero_absence_is_insufficient :
    ¬Reachable bottom.heap (some 0) twenty.id ∧ TowerReachable twoLevels 2 twenty.id := by
  constructor
  · rw [show some 0 = first bottom.chain from rfl,
      reachable_iff_mem _ _ _ (show Represents bottom.heap bottom.chain none by decide)]
    decide
  · refine ⟨1, by decide, ?_⟩
    exact (reachable_iff_mem upper.heap upper.chain twenty.id (by decide)).mpr (by decide)

-- A frozen cached predecessor can predate the victim's upper publication.
-- Its successor is greater than the victim, but the victim is still reachable.
def oldChain := [sentinel, ten, thirty]
def oldHeap := materialize oldChain
def frozenHeap := markHeap oldHeap ten [thirty]
def removedHeap := unlinkHeap frozenHeap sentinel [thirty]
def newHeap := insertHeap removedHeap sentinel twenty [thirty]
def newChain := [sentinel, twenty, thirty]

theorem frozen_predecessor_history :
    Execution [.erase 10, .silent, .insert 20] ⟨oldHeap, oldChain⟩ ⟨newHeap, newChain⟩ := by
  apply Execution.next (Step.mark oldHeap [sentinel] [thirty] ten 10 0 rfl rfl)
  apply Execution.next (Step.unlink frozenHeap [] [thirty] sentinel
    { ten with tag := .deleted } 0 rfl (by decide))
  apply Execution.next (Step.insert removedHeap [] [thirty] sentinel twenty 20 1
    (by decide) rfl rfl rfl (by decide) (by decide))
  exact Execution.done _

theorem frozen_greater_is_not_absence :
    newHeap ten.id = some (encode { ten with tag := .deleted } (some thirty.id)) ∧
    twenty.key = some 20 ∧ thirty.key = some 30 ∧
    Reachable newHeap (some 0) twenty.id := by
  refine ⟨by decide, rfl, rfl, ?_⟩
  exact (reachable_iff_mem newHeap newChain twenty.id (by decide)).mpr (by decide)

end Starfish.SkipList.Examples
