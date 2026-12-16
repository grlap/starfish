import Starfish.SkipListRefinement
import Starfish.SkipListCleanupExamples

/-!
A three-level schedule from the first publication to retirement. A delayed
builder publishes level one after the base mark, then stops before level
two. The new allocation replaces the snipped base entry before joining
the old one on level one. A helper wins the upper bypass.
-/

namespace Starfish.SkipList.RefinementExamples

open Starfish.SortedList.CAS Starfish.SortedList.CAS.Examples
open CleanupExamples (directory duplicate deadTwenty missing materialize_valid missing_valid)
open Projection

def base : State := ⟨startHeap, startChain⟩
def initialLevels : Levels := fun l => if l = 0 then base else missing

theorem base_valid : Routing.Valid directory base :=
  materialize_valid startChain (by decide) (by unfold PhysicalOrder; decide) (by
    intro c hc
    simp [startChain] at hc
    rcases hc with rfl | rfl | rfl | rfl <;> rfl)

theorem initial_valid : AllValid directory 3 initialLevels := by
  intro l _
  unfold initialLevels
  split
  · exact base_valid
  · exact missing_valid

def preds : Search.Preds := [some 1, some 0, some 0]

theorem initial_lower : LowerSlots 3 initialLevels := by
  intro l _ id r read j lt
  simp only [initialLevels, if_neg (show l ≠ 0 by omega)] at read
  obtain ⟨c, mem, eq, _⟩ := CleanupExamples.materialize_member
    (xs := [sentinel, thirty]) read
  subst id
  simp at mem
  rcases mem with rfl | rfl <;> unfold initialLevels <;> split <;> exact ⟨_, rfl⟩

/-- Visit both upper levels before the target is published there.
The bottom-level hint jumps from HEAD to key 10. -/
theorem hinted_search :
    ∃ history, Search.Run directory 3 20 0 history initialLevels (.done (some 2) preds) := by
  have start : Search.Run directory 3 20 0 [initialLevels] initialLevels (.enter 2 0 []) :=
    .start initial_valid initial_lower (by decide)
  have top := Search.Run.next start .plain
  have topRead := Search.Run.next top (.clean (r := encode sentinel (some 3)) rfl rfl)
  have down := Search.Run.next topRead (.stop (r := encode thirty none) rfl rfl (by decide))
  have mid := Search.Run.next down .plain
  have midRead := Search.Run.next mid (.clean (r := encode sentinel (some 3)) rfl rfl)
  have low := Search.Run.next midRead (.stop (r := encode thirty none) rfl rfl (by decide))
  have hint := Search.Run.next low (.hint (h := 1) (r := encode ten (some 2)) (capacity := 1)
    (by decide) (by decide) (by decide) rfl rfl)
  have read := Search.Run.next hint (.clean (r := encode ten (some 2)) rfl rfl)
  exact ⟨_, .next read (.stop (r := encode twenty (some 3)) rfl rfl (by decide))⟩

def baseMarked : State := ⟨markHeap base.heap twenty [thirty], [sentinel, ten, deadTwenty, thirty]⟩
def notifiedLevels := replaceLevel initialLevels 0 baseMarked
def lateUpper : State := ⟨insertHeap missing.heap sentinel twenty [thirty], [sentinel, twenty, thirty]⟩
def afterBuild := replaceLevel notifiedLevels 1 lateUpper
def sig := finish (notify {})

theorem delayed_builder : Build directory 3 2 afterBuild sig := by
  have start : Build directory 3 2 initialLevels {} :=
    .start (r := encode twenty (some 3)) (by decide) initial_valid initial_lower rfl rfl (by
      intro l pos _
      simp only [initialLevels, if_neg (show l ≠ 0 by omega)]
      rfl)
  have marked : Build directory 3 2 notifiedLevels {} :=
    .edit start (l := 0) (by decide)
      (.mark base.heap [sentinel, ten] [thirty] twenty 20 rfl rfl)
      (no_publication _ _) (by simp [PublishOK]) (by simp)
  have signal := Build.signal marked (by decide) (r := encode deadTwenty (some 3)) rfl (by decide) rfl
  have late : Build directory 3 2 afterBuild (notify {}) :=
    .edit signal (l := 1) (by decide)
      (.publish missing.heap [] [thirty] sentinel twenty rfl rfl rfl rfl
        (by decide) (by simp [rank, rankKey, thirty, twenty]))
      (by
        intro id eq j lt
        cases eq
        obtain rfl : j = 0 := by omega
        exact ⟨encode deadTwenty (some 3), rfl⟩)
      (by simp [PublishOK, notify]) (by
        intro _ turn
        obtain ⟨r, _, read, _⟩ := turn
        change none = some r at read
        contradiction)
  exact .complete late rfl

def bottomDone : State := ⟨unlinkHeap baseMarked.heap ten [thirty], [sentinel, ten, thirty]⟩
def reinserted : State :=
  ⟨insertHeap bottomDone.heap ten duplicate [thirty], [sentinel, ten, duplicate, thirty]⟩
def afterInsert := replaceLevel (replaceLevel afterBuild 0 bottomDone) 0 reinserted
def sameKey : State :=
  ⟨insertHeap lateUpper.heap sentinel duplicate [twenty, thirty], [sentinel, duplicate, twenty, thirty]⟩
def concurrent := replaceLevel afterInsert 1 sameKey

/-- The former schedule had no base allocation for identity 4. -/
theorem upper_only_rejected : ¬LowerSlots 3 (replaceLevel afterBuild 1 sameKey) := by
  intro lower
  obtain ⟨r, read⟩ := lower 1 (by decide) 4 (encode duplicate (some 2)) rfl 0 (by decide)
  change none = some r at read
  contradiction

def upperMarked : State :=
  ⟨markHeap sameKey.heap twenty [thirty], [sentinel, duplicate, deadTwenty, thirty]⟩
def marked := replaceLevel concurrent 1 upperMarked
def helped : State := ⟨unlinkHeap upperMarked.heap duplicate [thirty], [sentinel, duplicate, thirty]⟩
def afterRace := replaceLevel marked 1 helped
def last := afterRace

theorem readStep {l cache} {ls : Levels} {pc pc' last}
    (step : Routing.UnlinkStep directory 2 20 0 cache (ls l) pc none (ls l) pc')
    (rest : Walk directory 3 2 20 0 sig l cache ls pc' last) :
    Walk directory 3 2 20 0 sig l cache ls pc last := by
  have same : replaceLevel ls l (ls l) = ls := by
    funext j
    by_cases eq : j = l <;> simp [replaceLevel, eq]
  exact .localStep step (no_publication _ _) (by simp [PublishOK]) (by rwa [same])

theorem partial_level : Walk directory 3 2 20 0 sig 2 [] afterBuild (.load 0) afterBuild := by
  apply readStep (.successor (r := encode sentinel (some 3)) rfl rfl rfl ?_) .returned
  intro v read
  change none = some v at read
  contradiction

theorem equal_key_race :
    Walk directory 3 2 20 0 sig 1 [some 0] marked (.load 0) afterRace := by
  apply readStep (.clean (r := encode sentinel (some 4)) rfl rfl)
  apply readStep (.advance (c := encode duplicate (some 2)) (by decide) rfl rfl)
  apply readStep (.clean (r := encode duplicate (some 2)) rfl rfl)
  apply readStep (.save (v := encode deadTwenty (some 3)) rfl (by simp))
  apply Walk.localStep (next := helped)
    (.interfere (.snip upperMarked.heap [sentinel] [thirty] duplicate deadTwenty rfl (by decide)))
    (no_publication _ _) (by simp [PublishOK])
  -- The actual word equals the replacement, so this is reason 6.
  exact readStep (.lose (actual := ⟨some 3, .live⟩) (by decide)) .returned

theorem base_absent :
    Walk directory 3 2 20 0 sig 0 [some 0, some 0] afterRace (.load 1) last := by
  apply readStep (.clean (r := encode ten (some 4)) rfl rfl)
  apply readStep (.advance (c := encode duplicate (some 3)) (by decide) rfl rfl)
  apply readStep (.successor (r := encode duplicate (some 3)) rfl rfl rfl ?_) .returned
  intro v read
  change some (encode deadTwenty (some 3)) = some v at read
  cases read
  rfl

/-- After a helper bypasses the UPDATE carrier, the first clean load
identifies the replacement itself, even though both keys are 20. -/
theorem helped_update :
    let spliced := updateHeap base.heap twenty duplicate [thirty]
    let s : State := ⟨unlinkHeap spliced ten [duplicate, thirty], [sentinel, ten, duplicate, thirty]⟩
    Routing.UnlinkStep directory 2 20 0 [] s (.load 1) none s (.done 5) := by
  apply Routing.UnlinkStep.successor (r := encode ten (some 4)) rfl rfl rfl
  intro v read
  change some (encode { twenty with tag := .updated } (some 4)) = some v at read
  cases read
  rfl

/-- With no key comparisons the reader can pass 30 and reach the end. -/
theorem identity_walk :
    Walk directory 3 2 20 0 sig 2 [] afterBuild (.load 0) afterBuild := by
  apply readStep (.clean (r := encode sentinel (some 3)) rfl rfl)
  apply readStep (.advance (c := encode thirty none) (by decide) rfl rfl)
  apply readStep (.clean (r := encode thirty none) rfl rfl)
  exact readStep .endOfList .returned

theorem complete_sweep : Sweep directory 3 2 20 0 sig preds 3 afterBuild last := by
  apply Sweep.scan (mid := afterBuild) (by intro _; exact fun r h => by cases h) partial_level
  apply Sweep.edit (l := 0) (next := bottomDone) (by decide)
    (.snip baseMarked.heap [sentinel] [thirty] ten deadTwenty rfl (by decide))
    (no_publication _ _) (by simp [PublishOK])
  apply Sweep.edit (l := 0) (next := reinserted) (by decide)
    (.publish bottomDone.heap [sentinel] [thirty] ten duplicate rfl rfl rfl rfl
      (by decide) (by simp [rank, rankKey, duplicate, thirty]))
    (base_order _ _) (by simp [PublishOK, duplicate])
  apply Sweep.edit (l := 1) (next := sameKey) (by decide)
    (.publish lateUpper.heap [] [twenty, thirty] sentinel duplicate rfl rfl rfl rfl
      (by decide) (by simp [rank, rankKey, duplicate, twenty, thirty]))
    (by
      intro id eq j lt
      cases eq
      obtain rfl : j = 0 := by omega
      exact ⟨encode duplicate (some 3), rfl⟩)
    (by simp [PublishOK, duplicate])
  apply Sweep.edit (l := 1) (next := upperMarked) (by decide)
    (.mark sameKey.heap [sentinel, duplicate] [thirty] twenty 20 rfl rfl)
    (no_publication _ _) (by simp [PublishOK])
  have dead : Marked (marked 1) 2 := by
    intro r h
    change some (encode deadTwenty (some 3)) = some r at h
    cases h
    decide
  exact .scan (fun _ => dead) equal_key_race (.scan (by simp) base_absent .finished)

theorem search_to_retirement :
    ¬TowerReachable last 3 2 ∧ ∃ retired, TowerRun 3 {} retired ∧
      Match directory 3 2 last retired ∧ retired.retirements = 1 ∧ retired.tickets = [] := by
  obtain ⟨_, search⟩ := hinted_search
  exact searched_delete search delayed_builder rfl rfl rfl rfl complete_sweep

/-- A search for 30 can descend via the new 20 and read its base slot. -/
theorem descend_after_reinsert :
    ∃ history, Search.Run directory 3 30 0 history last (.done (some 3) [some 4, some 4]) := by
  obtain ⟨_, _, _, ok, _⟩ := search_to_retirement
  have start : Search.Run directory 3 30 0 [last] last (.enter 1 0 []) :=
    .start ok.valid ok.lower (by decide)
  have head := Search.Run.next start .plain
  have edge := Search.Run.next head (.clean (r := encode sentinel (some 4)) rfl rfl)
  have advance := Search.Run.next edge (.advance (r := encode duplicate (some 3)) rfl rfl (by decide))
  have down := Search.Run.next advance (.stop (r := encode thirty none) rfl rfl (by decide))
  have base := Search.Run.next down .plain
  have read := Search.Run.next base (.clean (r := encode duplicate (some 3)) rfl rfl)
  exact ⟨_, .next read (.stop (r := encode thirty none) rfl rfl (by decide))⟩

/-- Without a traversal history it would be unsound to initialize the
cursor at an arbitrary equal key. Here identity 4 is before identity 2. -/
theorem arbitrarily_chosen_equal_pred_is_unsafe :
    ¬Routing.Cursor directory 20 4 CleanupExamples.upper 2 := by
  intro cursor
  have edge := Routing.observe CleanupExamples.upper_valid rfl cursor
    (r := encode twenty (some 3)) rfl rfl
  obtain ⟨_, j, eq, le⟩ := edge (by decide)
  cases eq
  exact (by decide : ¬rankKey (directory 3) ≤ 21) le

def staleBase : State :=
  ⟨markHeap base.heap ten [twenty, thirty], [sentinel, { ten with tag := .deleted }, twenty, thirty]⟩
def stale := replaceLevel initialLevels 0 staleBase
def cleaned : State := ⟨unlinkHeap staleBase.heap sentinel [twenty, thirty], [sentinel, twenty, thirty]⟩
def recovered := replaceLevel stale 0 cleaned

/-- The hint is valid when chosen and frozen by the next load. Recovery
returns HEAD and the searching thread itself helps bypass the mark. -/
theorem hint_frozen_after_selection :
    ∃ history, Search.Run directory 3 20 0 history recovered (.done (some 2) [some 0]) := by
  have start : Search.Run directory 3 20 0 [initialLevels] initialLevels (.enter 0 0 []) :=
    .start initial_valid initial_lower (by decide)
  have hint := Search.Run.next start (.hint (h := 1) (r := encode ten (some 2)) (capacity := 1)
    (by decide) (by decide) (by decide) rfl rfl)
  have freeze := Search.Run.next hint (.interference (l := 0) (t := staleBase)
    (by decide) (.mark base.heap [sentinel] [twenty, thirty] ten 10 rfl rfl) (no_publication _ _))
  let dead := encode { ten with tag := .deleted } (some 2)
  have restart := Search.Run.next freeze (.stale (r := dead) rfl (by unfold dead; decide))
  have root := Search.Run.next restart (.retry (fun _ => false))
  have edge := Search.Run.next root (.clean (r := encode sentinel (some 1)) rfl rfl)
  have save := Search.Run.next edge (.save (r := dead) rfl (by unfold dead; decide))
  have win : Routing.Bypass directory staleBase cleaned 0 0 1 dead :=
    ⟨.snip staleBase.heap [] [twenty, thirty] sentinel { ten with tag := .deleted } rfl
      (by decide), by unfold dead; decide, (congrArg Prod.fst (unlink_is_cas staleBase.heap []
        [twenty, thirty] sentinel { ten with tag := .deleted } 0 (by decide) rfl)).symm⟩
  have snip := Search.Run.next save (.snip (t := cleaned) win)
  exact ⟨_, .next snip (.stop (r := encode twenty (some 3)) rfl rfl (by decide))⟩

end Starfish.SkipList.RefinementExamples
