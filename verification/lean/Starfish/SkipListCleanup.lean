import Starfish.SkipListUnlink
import Starfish.SkipListLevels
import Starfish.SkipListTower

/-!
# Certified multi-level cleanup under quiescent publication

Each shared level may continue changing while cleanup proceeds. A single immutable
key directory ties all projected heaps together. The selected victim is not
published again: this is the explicit interface to the tower handshake, not a
claim that all Rust instructions have been refined. Completed levels carry ghost
certificates derived from successful CAS or a checked absence probe; unrelated
mutations cannot invalidate those certificates. No deallocation is modeled.
-/

namespace Starfish.SkipList

open Starfish.SortedList.CAS

def AllValid (directory : Nat → Option Nat) (height : Nat) (levels : Levels) : Prop :=
  ∀ level < height, Routing.Valid directory (levels level)

theorem all_valid_represented {directory height levels} (valid : AllValid directory height levels) :
    Represented levels height := fun level inside => (valid level inside).represented

theorem cross_level_key_agreement {directory height levels a b id r t}
    (valid : AllValid directory height levels) (ai : a < height) (bi : b < height)
    (ar : (levels a).heap id = some r) (br : (levels b).heap id = some t) : r.key = t.key := by
  exact ((valid a ai).keys id r ar).trans ((valid b bi).keys id t br).symm

theorem level_move_valid {directory height levels level next label}
    (valid : AllValid directory height levels) (inside : level < height)
    (move : Routing.Move directory label (levels level) next) :
    AllValid directory height (replaceLevel levels level next) := by
  intro other bounds
  by_cases eq : other = level
  · simpa [replaceLevel, eq] using Routing.move_valid move (valid level inside)
  · simpa [replaceLevel, eq] using valid other bounds

theorem move_first {directory label s next} (move : Routing.Move directory label s next) :
    first next.chain = first s.chain := by
  cases move with
  | publish h before => cases before <;> rfl
  | mark h before => cases before <;> rfl
  | splice h before => cases before <;> rfl
  | snip h before => cases before <;> rfl
  | idle => rfl

/-- The ghost result chain of an actual successful bypass is unique. -/
theorem bypass_absent {directory s next pred target thread saved}
    (valid : Routing.Valid directory s) (move : Routing.Move directory none s next)
    (predAllocated : ∃ r, s.heap pred = some r)
    (victim : ∃ r, s.heap target = some r ∧ r.next = saved ∧ saved.tag ≠ .live)
    (success : (execute s.heap
      ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).2 = .success)
    (effect : next.heap = (execute s.heap
      ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).1) :
    target ∉ next.chain.map Cell.id := by
  obtain ⟨checked, checkedMove, checkedEffect, absent⟩ :=
    Routing.successful_snip valid predAllocated victim success
  have heaps : next.heap = checked.heap := effect.trans checkedEffect.symm
  have chains : next.chain = checked.chain :=
    represents_unique checked.heap next.chain checked.chain
      (heaps ▸ (Routing.move_valid move valid).represented)
      (Routing.move_valid checkedMove valid).represented
      ((move_first move).trans (move_first checkedMove).symm)
  simpa [chains] using absent

structure Cleanup where
  levels : Levels
  cleared : Nat → Bool := fun _ => false

structure CleanupValid (directory : Nat → Option Nat) (height target : Nat) (s : Cleanup) : Prop where
  levels : AllValid directory height s.levels
  certificates : ∀ level < height, s.cleared level = true →
    target ∉ (s.levels level).chain.map Cell.id

inductive CleanupMove (directory : Nat → Option Nat) (height target key : Nat) :
    Cleanup → Cleanup → Prop where
  /-- Interference can publish any identity except the quiescent victim. -/
  | interfere (s level next label) (inside : level < height)
      (move : Routing.Move directory label (s.levels level) next)
      (quiescent : label ≠ some target) :
      CleanupMove directory height target key s
        { s with levels := replaceLevel s.levels level next }
  | probe (s level pred) (inside : level < height)
      (accepted : Routing.absenceProbe (s.levels level).heap pred key = true) :
      CleanupMove directory height target key s
        { s with cleared := setLevel s.cleared level true }
  /-- Saved clean/null observation followed by arbitrary per-level interference. -/
  | delayedNull (s level pred snapshot p) (inside : level < height)
      (snapshotValid : Routing.Valid directory snapshot)
      (history : Routing.QuietRun directory target snapshot (s.levels level))
      (observed : snapshot.heap pred = some p) (live : p.next.tag = .live)
      (below : rankKey p.key < key + 1) (null : p.next.ptr = none) :
      CleanupMove directory height target key s { s with cleared := setLevel s.cleared level true }
  /-- Separate predecessor-word and successor-key loads; no atomic snapshot of
  both loads is required. The local history is a ghost execution witness. -/
  | delayedGreater (s level pred snapshot p curr c) (inside : level < height)
      (snapshotValid : Routing.Valid directory snapshot)
      (history : Routing.QuietRun directory target snapshot (s.levels level))
      (observed : snapshot.heap pred = some p) (live : p.next.tag = .live)
      (below : rankKey p.key < key + 1) (successor : p.next.ptr = some curr)
      (laterRead : (s.levels level).heap curr = some c) (greater : key + 1 < rankKey c.key) :
      CleanupMove directory height target key s { s with cleared := setLevel s.cleared level true }
  | bypass (s level pred thread saved next) (inside : level < height)
      (move : Routing.Move directory none (s.levels level) next)
      (predAllocated : ∃ r, (s.levels level).heap pred = some r)
      (victim : ∃ r, (s.levels level).heap target = some r ∧ r.next = saved ∧ saved.tag ≠ .live)
      (success : (execute (s.levels level).heap
        ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).2 = .success)
      (effect : next.heap = (execute (s.levels level).heap
        ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).1) :
      CleanupMove directory height target key s
        { levels := replaceLevel s.levels level next, cleared := setLevel s.cleared level true }

theorem cleanup_move_valid {directory height target key s next}
    (move : CleanupMove directory height target key s next)
    (targetKey : directory target = some key) (valid : CleanupValid directory height target s) :
    CleanupValid directory height target next := by
  cases move with
  | interfere level next label inside move quiet =>
    refine ⟨level_move_valid valid.levels inside move, ?_⟩
    intro other bounds cleared member
    by_cases eq : other = level
    · subst other
      exact valid.certificates level inside cleared
        (Routing.move_no_resurrection move quiet (by simpa [replaceLevel] using member))
    · exact valid.certificates other bounds cleared (by simpa [replaceLevel, eq] using member)
  | probe level pred inside accepted =>
    refine ⟨valid.levels, ?_⟩
    intro other bounds cleared
    by_cases eq : other = level
    · subst other; exact Routing.absence_probe_sound (valid.levels level inside) targetKey accepted
    · exact valid.certificates other bounds (by simpa [setLevel, eq] using cleared)
  | bypass level pred thread saved next inside move allocated victim success effect =>
    refine ⟨level_move_valid valid.levels inside move, ?_⟩
    intro other bounds cleared
    by_cases eq : other = level
    · subst other
      simpa [replaceLevel] using bypass_absent (valid.levels level inside) move allocated victim success effect
    · simpa [replaceLevel, eq] using valid.certificates other bounds
        (by simpa [setLevel, eq] using cleared)
  | delayedNull level pred snapshot p inside snapshotValid history observed live below null =>
    refine ⟨valid.levels, ?_⟩
    intro other bounds cleared
    by_cases eq : other = level
    · subst other
      exact Routing.delayed_null_absent history snapshotValid targetKey observed live below null
    · exact valid.certificates other bounds (by simpa [setLevel, eq] using cleared)
  | delayedGreater level pred snapshot p curr c inside snapshotValid history observed live below successor laterRead greater =>
    refine ⟨valid.levels, ?_⟩
    intro other bounds cleared
    by_cases eq : other = level
    · subst other
      exact Routing.delayed_greater_absent history snapshotValid targetKey observed live below successor laterRead greater
    · exact valid.certificates other bounds (by simpa [setLevel, eq] using cleared)

/-- A successful CAS has a model successor; adjacency is not supplied by the
caller. This is the operational entry point to the ghost bypass constructor. -/
theorem cleanup_bypass_enabled {directory height target key s level pred thread saved}
    (valid : CleanupValid directory height target s) (inside : level < height)
    (predAllocated : ∃ r, (s.levels level).heap pred = some r)
    (victim : ∃ r, (s.levels level).heap target = some r ∧ r.next = saved ∧ saved.tag ≠ .live)
    (success : (execute (s.levels level).heap
      ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).2 = .success) :
    ∃ next, CleanupMove directory height target key s next ∧ next.cleared level = true ∧
      (next.levels level).heap = (execute (s.levels level).heap
        ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).1 := by
  obtain ⟨next, move, effect, _⟩ :=
    Routing.successful_snip (valid.levels level inside) predAllocated victim success
  refine ⟨_, .bypass s level pred thread saved next inside move predAllocated victim success effect, ?_, ?_⟩
  · simp [setLevel]
  · simpa [replaceLevel] using effect

inductive CleanupRun (directory : Nat → Option Nat) (height target key : Nat) :
    Cleanup → Cleanup → Prop where
  | done (s) : CleanupRun directory height target key s s
  | next {s mid last} (move : CleanupMove directory height target key s mid)
      (rest : CleanupRun directory height target key mid last) :
      CleanupRun directory height target key s last

theorem cleanup_move_projection {directory height target key s next level}
    (move : CleanupMove directory height target key s next) :
    Routing.QuietRun directory target (s.levels level) (next.levels level) := by
  cases move with
  | interfere touched next label inside localMove quiet =>
    by_cases eq : level = touched
    · simpa [replaceLevel, eq] using Routing.QuietRun.next localMove quiet (.done _)
    · simpa [replaceLevel, eq] using Routing.QuietRun.done (directory := directory) (target := target) (s.levels level)
  | bypass touched pred thread saved next inside localMove allocated victim success effect =>
    by_cases eq : level = touched
    · simpa [replaceLevel, eq] using Routing.QuietRun.next localMove (by simp) (.done _)
    · simpa [replaceLevel, eq] using Routing.QuietRun.done (directory := directory) (target := target) (s.levels level)
  | probe => exact .done _
  | delayedNull => exact .done _
  | delayedGreater => exact .done _

/-- Any whole-cleanup execution projects to the local interference history
required by the delayed-load and saved-frozen-word theorems. -/
theorem cleanup_run_projection {directory height target key s last level}
    (run : CleanupRun directory height target key s last) :
    Routing.QuietRun directory target (s.levels level) (last.levels level) := by
  induction run with
  | done => exact .done _
  | next move rest ih => exact Routing.quiet_run_trans (cleanup_move_projection move) ih

theorem cleanup_run_valid {directory height target key s last}
    (run : CleanupRun directory height target key s last)
    (targetKey : directory target = some key) (valid : CleanupValid directory height target s) :
    CleanupValid directory height target last := by
  induction run with
  | done => exact valid
  | next move rest ih => exact ih (cleanup_move_valid move targetKey valid)

/-- Checked levels can be accumulated in any order, with arbitrary unrelated
mutations between them. Completion implies current all-level heap unreachability. -/
theorem completed_cleanup_unreachable {directory height target key s last}
    (run : CleanupRun directory height target key s last)
    (targetKey : directory target = some key) (valid : CleanupValid directory height target s)
    (completed : ∀ level < height, last.cleared level = true) :
    ¬TowerReachable last.levels height target := by
  have final := cleanup_run_valid run targetKey valid
  exact (tower_unreachable_iff _ _ _ (all_valid_represented final.levels)).mpr
    (fun level inside => final.certificates level inside (completed level inside))

/-- Conditional bridge for the certificate model. SkipListProjection and
SkipListSweep derive agreement and retirement for the joint execution. -/
theorem certified_retirement {directory height target key s last tower owner rest}
    (run : CleanupRun directory height target key s last)
    (targetKey : directory target = some key) (valid : CleanupValid directory height target s)
    (completed : ∀ level < height, last.cleared level = true)
    (agreement : ∀ level < height, tower.linked level = true ↔
      Reachable (last.levels level).heap (first (last.levels level).chain) target)
    (ownership : TowerInvariant height tower) (ticket : tower.tickets = owner :: rest) :
    let retired := { tower with tickets := rest, retirements := tower.retirements + 1 }
    TowerStep height tower retired ∧ retired.retirements = 1 ∧
      ¬TowerReachable last.levels height target := by
  have absent := completed_cleanup_unreachable run targetKey valid completed
  have step : TowerStep height tower { tower with tickets := rest, retirements := tower.retirements + 1 } := by
    apply TowerStep.retire tower owner rest ticket
    intro level inside
    cases eq : tower.linked level with
    | false => rfl
    | true => exact False.elim (absent ⟨level, inside, (agreement level inside).mp eq⟩)
  have bound := retirement_at_most_one (tower_step_invariant step ownership)
  exact ⟨step, by dsimp at bound ⊢; omega, absent⟩

end Starfish.SkipList
