import Starfish.SkipListCleanup
import Starfish.SkipListExamples

/-!
Kernel-checked multi-level executions: equal-key routing nodes, independent
level deletion, publication by another node between cleanup certificates, and
an absent partial-tower level. These are executions of the published-slot model,
not instrumented Rust traces. The final bridge exercises the ownership theorem.
-/

namespace Starfish.SkipList.CleanupExamples

open Starfish.SortedList.CAS
open Starfish.SortedList.CAS.Examples

def directory : Nat → Option Nat
  | 1 => some 10
  | 2 => some 20
  | 3 => some 30
  | 4 => some 20
  | 5 => some 15
  | _ => none

def duplicate : Cell := ⟨4, some 20, .live⟩
def middle : Cell := ⟨5, some 15, .live⟩
def deadTwenty : Cell := { twenty with tag := .deleted }

theorem materialize_member {xs : List Cell} {id r} (hr : materialize xs id = some r) :
    ∃ c ∈ xs, c.id = id ∧ c.key = r.key := by
  induction xs with
  | nil => simp [materialize] at hr
  | cons c cs ih =>
    by_cases eq : id = c.id
    · simp [materialize, write, eq] at hr
      subst r
      exact ⟨c, by simp, eq.symm, rfl⟩
    · obtain ⟨other, hm, oi, ok⟩ := ih (by simpa [materialize, write, eq] using hr)
      exact ⟨other, by simp [hm], oi, ok⟩

theorem materialize_valid (xs : List Cell)
    (rep : Represents (materialize xs) xs none) (sorted : PhysicalOrder xs)
    (keys : ∀ c ∈ xs, c.key = directory c.id) :
    Routing.Valid directory ⟨materialize xs, xs⟩ := by
  refine ⟨rep, ?_, sorted, ?_⟩
  · intro id r hr _
    obtain ⟨c, hc, ci, _⟩ := materialize_member hr
    exact ⟨c, hc, ci⟩
  · intro id r hr
    obtain ⟨c, hc, ci, ck⟩ := materialize_member hr
    exact ck.symm.trans (ci ▸ keys c hc)

def bottom : State := ⟨materialize [sentinel, ten, deadTwenty, thirty],
  [sentinel, ten, deadTwenty, thirty]⟩
def upper : State := ⟨materialize [sentinel, duplicate, twenty, thirty],
  [sentinel, duplicate, twenty, thirty]⟩
def missing : State := ⟨materialize [sentinel, thirty], [sentinel, thirty]⟩
def levels : Levels := fun level => if level = 0 then bottom else if level = 1 then upper else missing
def start : Cleanup := ⟨levels, fun _ => false⟩

theorem bottom_valid : Routing.Valid directory bottom :=
  materialize_valid _ (by decide) (by unfold PhysicalOrder; decide) (by
    intro c hc
    simp at hc
    rcases hc with rfl | rfl | rfl | rfl <;> rfl)
theorem upper_valid : Routing.Valid directory upper :=
  materialize_valid _ (by decide) (by unfold PhysicalOrder; decide) (by
    intro c hc
    simp at hc
    rcases hc with rfl | rfl | rfl | rfl <;> rfl)
theorem missing_valid : Routing.Valid directory missing :=
  materialize_valid _ (by decide) (by unfold PhysicalOrder; decide) (by
    intro c hc
    simp at hc
    rcases hc with rfl | rfl <;> rfl)

theorem start_valid : CleanupValid directory 3 twenty.id start := by
  constructor
  · intro level _
    dsimp [start, levels]
    split
    · exact bottom_valid
    · split
      · exact upper_valid
      · exact missing_valid
  · simp [start]

-- Both same-key upper slots are live: strict set ordering is the wrong invariant.
example : visible upper.chain = [20, 20, 30] := rfl
example : ¬Starfish.SortedList.Ordered (visible upper.chain) := by
  change ¬Starfish.SortedList.Ordered [20, 20, 30]
  simp [Starfish.SortedList.Ordered]
example : Routing.absenceProbe upper.heap duplicate.id 20 = false := by decide

def snippedBottom : State := ⟨unlinkHeap bottom.heap ten [thirty], [sentinel, ten, thirty]⟩
def bottomCleared : Cleanup :=
  ⟨replaceLevel levels 0 snippedBottom, setLevel start.cleared 0 true⟩
def withInterference : State :=
  ⟨insertHeap snippedBottom.heap ten middle [thirty], [sentinel, ten, middle, thirty]⟩
def interfered : Cleanup := { bottomCleared with
  levels := replaceLevel bottomCleared.levels 0 withInterference }
def partialChecked : Cleanup := { interfered with cleared := setLevel interfered.cleared 2 true }
def markedUpper : State := ⟨markHeap upper.heap twenty [thirty], [sentinel, duplicate, deadTwenty, thirty]⟩
def marking : Cleanup := { partialChecked with levels := replaceLevel partialChecked.levels 1 markedUpper }
def snippedUpper : State := ⟨unlinkHeap markedUpper.heap duplicate [thirty], [sentinel, duplicate, thirty]⟩
def finish : Cleanup := ⟨replaceLevel marking.levels 1 snippedUpper, setLevel marking.cleared 1 true⟩

theorem cleanup_with_interference : CleanupRun directory 3 twenty.id 20 start finish := by
  apply CleanupRun.next (CleanupMove.bypass start 0 ten.id 0 ⟨some thirty.id, .deleted⟩ snippedBottom
    (by decide) (Routing.Move.snip bottom.heap [sentinel] [thirty] ten deadTwenty rfl (by decide))
    ⟨encode ten (some twenty.id), by decide⟩
    ⟨encode deadTwenty (some thirty.id), by decide, rfl, by decide⟩ (by decide) ?_)
  · apply CleanupRun.next (CleanupMove.interfere bottomCleared 0 withInterference (some middle.id)
      (by decide) (Routing.Move.publish snippedBottom.heap [sentinel] [thirty] ten middle
        (by decide) rfl rfl rfl (by decide) (by decide)) (by decide))
    apply CleanupRun.next (CleanupMove.probe interfered 2 sentinel.id (by decide) (by decide))
    apply CleanupRun.next (CleanupMove.interfere partialChecked 1 markedUpper none
      (by decide) (Routing.Move.mark upper.heap [sentinel, duplicate] [thirty] twenty 20 rfl rfl) (by decide))
    apply CleanupRun.next (CleanupMove.bypass marking 1 duplicate.id 0 ⟨some thirty.id, .deleted⟩ snippedUpper
      (by decide) (Routing.Move.snip markedUpper.heap [sentinel] [thirty] duplicate deadTwenty rfl (by decide))
      ⟨encode duplicate (some twenty.id), by decide⟩
      ⟨encode deadTwenty (some thirty.id), by decide, rfl, by decide⟩ (by decide) ?_)
    · exact CleanupRun.done finish
    · exact (congrArg Prod.fst (unlink_is_cas markedUpper.heap [sentinel] [thirty]
        duplicate deadTwenty 0 (by decide) rfl)).symm
  · exact (congrArg Prod.fst (unlink_is_cas bottom.heap [sentinel] [thirty]
      ten deadTwenty 0 (by decide) rfl)).symm

theorem all_checked : ∀ level < 3, finish.cleared level = true := by
  intro level bounds
  simp [finish, marking, partialChecked, interfered, bottomCleared, start, setLevel]
  omega

theorem all_levels_unreachable : ¬TowerReachable finish.levels 3 twenty.id :=
  completed_cleanup_unreachable cleanup_with_interference rfl start_valid all_checked

example : Routing.absenceProbe Starfish.SkipList.Examples.newHeap ten.id 20 = false := by decide

def ownerTower : Tower :=
  { handshake := Starfish.SkipList.finish (notify {})
    linked := fun _ => false
    marked := fun _ => true
    tickets := [.inserter] }

theorem owner_valid : TowerInvariant 3 ownerTower := by
  constructor
  · exact Or.inr (Or.inr (Or.inr (Or.inl rfl)))
  · intros; rfl
  · intros; rfl
  · intro owner hm; exact hm
  · rfl
  · intros; rfl
  · intros; rfl
  · intros; rfl

theorem retire_after_checked_cleanup :
    let retired := { ownerTower with tickets := [], retirements := ownerTower.retirements + 1 }
    TowerStep 3 ownerTower retired ∧ retired.retirements = 1 ∧
      ¬TowerReachable finish.levels 3 twenty.id := by
  apply certified_retirement cleanup_with_interference rfl start_valid all_checked ?_ owner_valid rfl
  intro level inside
  constructor
  · simp [ownerTower]
  · intro path; exact False.elim (all_levels_unreachable ⟨level, inside, path⟩)

-- The old clean predecessor can be detached between the word and key loads.
def dyingPred : State := ⟨markHeap snippedBottom.heap ten [thirty],
  [sentinel, { ten with tag := .deleted }, thirty]⟩
def detachedPred : State := ⟨unlinkHeap dyingPred.heap sentinel [thirty], [sentinel, thirty]⟩

theorem snipped_bottom_valid : Routing.Valid directory snippedBottom :=
  Routing.move_valid (Routing.Move.snip bottom.heap [sentinel] [thirty] ten deadTwenty rfl (by decide)) bottom_valid

theorem pred_dies_between_loads : Routing.QuietRun directory twenty.id snippedBottom detachedPred := by
  apply Routing.QuietRun.next (Routing.Move.mark snippedBottom.heap [sentinel] [thirty] ten 10 rfl rfl) (by decide)
  apply Routing.QuietRun.next (Routing.Move.snip dyingPred.heap [] [thirty] sentinel
    { ten with tag := .deleted } rfl (by decide)) (by decide)
  exact .done _

example : Routing.absenceProbe detachedPred.heap ten.id 20 = false := by decide

theorem delayed_greater_after_pred_death : twenty.id ∉ detachedPred.chain.map Cell.id :=
  Routing.delayed_greater_absent pred_dies_between_loads snipped_bottom_valid rfl
    (pred := ten.id) (p := encode ten (some thirty.id)) (curr := thirty.id)
    (c := encode thirty none) (by decide) rfl (by decide) rfl (by decide) (by decide)

-- A null observation remains useful even if another node fills that gap.
def short : State := ⟨materialize [sentinel, ten], [sentinel, ten]⟩
def appended : State := ⟨insertHeap short.heap ten middle [], [sentinel, ten, middle]⟩
theorem short_valid : Routing.Valid directory short :=
  materialize_valid _ (by decide) (by unfold PhysicalOrder; decide) (by
    intro c hc; simp at hc; rcases hc with rfl | rfl <;> rfl)

theorem append_after_null : Routing.QuietRun directory twenty.id short appended := by
  apply Routing.QuietRun.next (Routing.Move.publish short.heap [sentinel] [] ten middle
    (by decide) rfl rfl rfl (by decide) (by simp)) (by decide)
  exact .done _

example : Routing.absenceProbe appended.heap ten.id 20 = false := by decide

theorem delayed_null_after_insert : twenty.id ∉ appended.chain.map Cell.id :=
  Routing.delayed_null_absent append_after_null short_valid rfl
    (pred := ten.id) (p := encode ten none) (by decide) rfl (by decide) rfl

-- A stale bypass must fail when another insertion changes its expected word.
def raced : State := ⟨insertHeap bottom.heap ten middle [deadTwenty, thirty],
  [sentinel, ten, middle, deadTwenty, thirty]⟩
def staleAttempt : Attempt := ⟨0, ten.id, ⟨some twenty.id, .live⟩, ⟨some thirty.id, .live⟩⟩
example : (execute raced.heap staleAttempt).2 = .mismatch ⟨some middle.id, .live⟩ := by decide
example : (execute raced.heap staleAttempt).1 = raced.heap :=
  failed_cas_preserves_heap raced.heap staleAttempt false (by decide)

-- Without publication quiescence, a previously absent upper slot can appear.
def republished : State := ⟨insertHeap missing.heap sentinel twenty [thirty], [sentinel, twenty, thirty]⟩
theorem absence_without_quiescence_is_unstable :
    Routing.Move directory (some twenty.id) missing republished ∧
    Routing.absenceProbe missing.heap sentinel.id 20 = true ∧
    twenty.id ∈ republished.chain.map Cell.id := by
  exact ⟨Routing.Move.publish missing.heap [] [thirty] sentinel twenty (by decide)
    rfl rfl rfl (by decide) (by decide), by decide, by decide⟩

end Starfish.SkipList.CleanupExamples
