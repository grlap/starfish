import Starfish.SkipListHandshake

/-!
# One published skip-list tower under concurrent deletion

`linked` abstracts root reachability at each level; a successful validated snip
clears it. Proving that the Rust multi-level traversal establishes that snip's
precondition is a separate refinement obligation. `tickets` are ghost cleanup
continuations, created by the two RMW branches and consumed by return from
physical deletion; there is no extra runtime lock or retirement flag.
-/

namespace Starfish.SkipList

structure Tower where
  handshake : Handshake := {}
  linked : Nat → Bool := fun level => level == 0
  marked : Nat → Bool := fun _ => false
  tickets : List Owner := []
  retirements : Nat := 0

def setLevel (slots : Nat → Bool) (level : Nat) (value : Bool) : Nat → Bool :=
  fun other => if other = level then value else slots other

def finishTower (s : Tower) : Tower :=
  { s with
    handshake := finish s.handshake
    tickets := if s.handshake.word.hasPending then .inserter :: s.tickets else s.tickets }

def notifyTower (s : Tower) : Tower :=
  { s with
    handshake := notify s.handshake
    tickets := if s.handshake.word = .finished then .deleter :: s.tickets else s.tickets }

inductive TowerStep (height : Nat) : Tower → Tower → Prop where
  /-- Plain stores only touch unpublished upper slots while the builder runs. -/
  | prepare (s level) (upper : 0 < level) (inside : level < height)
      (building : s.handshake.finished = false) (unlinked : s.linked level = false) :
      TowerStep height s { s with marked := setLevel s.marked level false }
  /-- Allows a publication racing a level-0 mark after its loop-top check.
  No premise forbids logical deletion here: that is precisely the hard race. -/
  | publish (s level) (upper : 0 < level) (inside : level < height)
      (building : s.handshake.finished = false) (unlinked : s.linked level = false) :
      TowerStep height s { s with linked := setLevel s.linked level true }
  | markZero (s) (winner : s.marked 0 = false) :
      TowerStep height s { s with marked := setLevel s.marked 0 true }
  | finish (s) (once : s.handshake.finished = false) : TowerStep height s (finishTower s)
  /-- Only the winner of logical deletion performs this once. -/
  | notify (s) (deleted : s.marked 0 = true) (once : s.handshake.notified = false) :
      TowerStep height s (notifyTower s)
  | markUpper (s owner level) (permission : owner ∈ s.tickets)
      (upper : 0 < level) (inside : level < height) :
      TowerStep height s { s with marked := setLevel s.marked level true }
  /-- Any traversal can help unlink a marked slot, including level 0 before
  tower completion. This does not issue a cleanup/retirement ticket. -/
  | snip (s level) (inside : level < height) (marked : s.marked level = true) :
      TowerStep height s { s with linked := setLevel s.linked level false }
  | retire (s owner rest) (permission : s.tickets = owner :: rest)
      (unreachable : ∀ level < height, s.linked level = false) :
      TowerStep height s { s with tickets := rest, retirements := s.retirements + 1 }
  | stutter (s) : TowerStep height s s

structure TowerInvariant (height : Nat) (s : Tower) : Prop where
  handshake : HandshakeValid s.handshake
  notifiedMarked : s.handshake.notified = true → s.marked 0 = true
  upperQuiescent : ∀ level, 0 < level → s.marked level = true → s.handshake.finished = true
  ticketOwner : ∀ owner ∈ s.tickets, owner ∈ s.handshake.claims
  conservation : s.retirements + s.tickets.length = s.handshake.claims.length
  retiredQuiescent : 0 < s.retirements → s.handshake.finished = true
  retiredUnlinked : 0 < s.retirements → ∀ level, s.linked level = false
  outside : ∀ level, height ≤ level → s.linked level = false

theorem initial_tower (height : Nat) (positive : 0 < height) : TowerInvariant height {} := by
  constructor
  · exact Or.inl rfl
  · simp
  · simp
  · simp
  · rfl
  · simp
  · simp
  · intro level outside
    simp only [beq_eq_false_iff_ne]
    omega

theorem ticket_quiescent {height s owner} (inv : TowerInvariant height s)
    (ticket : owner ∈ s.tickets) : s.handshake.finished = true ∧ s.marked 0 = true := by
  have h := handshake_owner_quiescent inv.handshake (inv.ticketOwner owner ticket)
  exact ⟨h.1, inv.notifiedMarked h.2⟩

theorem retirement_at_most_one {height s} (inv : TowerInvariant height s) : s.retirements ≤ 1 := by
  have bound := handshake_at_most_one inv.handshake
  have count := inv.conservation
  omega

/-- Once both RMWs have run, the unique cleanup is either still outstanding or
has retired. This is ownership accounting, not a scheduling/progress claim. -/
theorem cleanup_conservation {height s} (inv : TowerInvariant height s)
    (finished : s.handshake.finished = true) (notified : s.handshake.notified = true) :
    s.retirements + s.tickets.length = 1 := by
  obtain ⟨owner, claims⟩ := handshake_both_exactly_one inv.handshake finished notified
  simpa [claims] using inv.conservation

theorem builder_no_cleanup {height s} (inv : TowerInvariant height s)
    (building : s.handshake.finished = false) : s.tickets = [] ∧ s.retirements = 0 := by
  have empty : s.tickets = [] := by
    cases ht : s.tickets with
    | nil => rfl
    | cons owner rest =>
      have done := (ticket_quiescent (owner := owner) inv (by simp [ht])).1
      simp [building] at done
  have count : s.retirements = 0 := by
    by_cases zero : s.retirements = 0
    · exact zero
    · have done := inv.retiredQuiescent (by omega)
      simp [building] at done
  exact ⟨empty, count⟩

theorem tower_step_invariant {height s next} (step : TowerStep height s next)
    (inv : TowerInvariant height s) : TowerInvariant height next := by
  cases step with
  | prepare level upper inside building unlinked =>
    have zero := (builder_no_cleanup inv building).2
    refine { inv with notifiedMarked := ?_, upperQuiescent := ?_, retiredUnlinked := ?_ }
    · intro notified
      simpa [setLevel, show 0 ≠ level by omega] using inv.notifiedMarked notified
    · intro other positive marked
      by_cases eq : other = level
      · simp [setLevel, eq] at marked
      · exact inv.upperQuiescent other positive (by simpa [setLevel, eq] using marked)
    · simp [zero]
  | publish level upper inside building unlinked =>
    have zero := (builder_no_cleanup inv building).2
    refine { inv with retiredUnlinked := ?_, outside := ?_ }
    · simp [zero]
    · intro other outside
      simpa [setLevel, show other ≠ level by omega] using inv.outside other outside
  | markZero winner =>
    refine { inv with notifiedMarked := ?_, upperQuiescent := ?_ }
    · intro _; simp [setLevel]
    · intro level upper marked
      exact inv.upperQuiescent level upper (by simpa [setLevel, show level ≠ 0 by omega] using marked)
  | finish once =>
    have valid := handshake_step_valid (.finish s.handshake once) inv.handshake
    refine ⟨valid, ?_, ?_, ?_, ?_, ?_, ?_, inv.outside⟩
    · exact inv.notifiedMarked
    · intros; rfl
    · intro owner hm
      simp only [finishTower] at hm ⊢
      simp only [finish]
      by_cases hp : s.handshake.word.hasPending = true
      · simp only [hp, if_true, List.mem_cons] at hm ⊢
        exact hm.elim Or.inl (fun member => Or.inr (inv.ticketOwner owner member))
      · simpa only [hp, Bool.false_eq_true, if_false] using inv.ticketOwner owner
          (by simpa only [hp, Bool.false_eq_true, if_false] using hm)
    · simp only [finishTower, finish]
      split
      · simp only [List.length_cons]; have count := inv.conservation; omega
      · exact inv.conservation
    · intros; rfl
    · exact inv.retiredUnlinked
  | notify deleted once =>
    have valid := handshake_step_valid (.notify s.handshake once) inv.handshake
    refine ⟨valid, ?_, inv.upperQuiescent, ?_, ?_, inv.retiredQuiescent,
      inv.retiredUnlinked, inv.outside⟩
    · intro _; exact deleted
    · intro owner hm
      simp only [notifyTower] at hm ⊢
      simp only [notify]
      by_cases hp : s.handshake.word = .finished
      · simp only [hp, if_true, List.mem_cons] at hm ⊢
        exact hm.elim Or.inl (fun member => Or.inr (inv.ticketOwner owner member))
      · simp only [if_neg hp] at hm ⊢
        exact inv.ticketOwner owner hm
    · simp only [notifyTower, notify]
      split
      · simp only [List.length_cons]; have count := inv.conservation; omega
      · exact inv.conservation
  | markUpper owner level permission upper inside =>
    have done := (ticket_quiescent inv permission).1
    refine { inv with notifiedMarked := ?_, upperQuiescent := ?_ }
    · intro notified
      simpa [setLevel, show 0 ≠ level by omega] using inv.notifiedMarked notified
    · intros; exact done
  | snip level inside marked =>
    refine { inv with retiredUnlinked := ?_, outside := ?_ }
    · intro retired other
      simp [setLevel, inv.retiredUnlinked retired other]
    · intro other outside
      simp [setLevel, inv.outside other outside]
  | retire owner rest permission unreachable =>
    have ticket : owner ∈ s.tickets := by simp [permission]
    have done := (ticket_quiescent inv ticket).1
    refine { inv with ticketOwner := ?_, conservation := ?_, retiredQuiescent := ?_, retiredUnlinked := ?_ }
    · intro other hm
      exact inv.ticketOwner other (by simp [permission, hm])
    · have count := inv.conservation
      simp only [permission, List.length_cons] at count
      simp only
      omega
    · intro _; exact done
    · intro _ level
      by_cases inside : level < height
      · exact unreachable level inside
      · exact inv.outside level (by omega)
  | stutter => exact inv

inductive TowerRun (height : Nat) : Tower → Tower → Prop where
  | done (s) : TowerRun height s s
  | next {s mid last} (step : TowerStep height s mid) (rest : TowerRun height mid last) :
      TowerRun height s last

theorem tower_run_invariant {height s last} (run : TowerRun height s last)
    (inv : TowerInvariant height s) : TowerInvariant height last := by
  induction run with
  | done => exact inv
  | next step rest ih => exact ih (tower_step_invariant step inv)

/-- Arbitrary finite schedules, arbitrary positive tower height. Nothing can
re-publish a retired node at an upper level; at most one retirement is issued. -/
theorem tower_from_initial {height last} (positive : 0 < height) (run : TowerRun height {} last) :
    last.retirements ≤ 1 ∧
    (0 < last.retirements → last.handshake.finished = true ∧ ∀ level, last.linked level = false) := by
  have inv := tower_run_invariant run (initial_tower height positive)
  exact ⟨retirement_at_most_one inv, fun retired =>
    ⟨inv.retiredQuiescent retired, inv.retiredUnlinked retired⟩⟩

theorem prepare_cannot_erase_mark {height s level} (inv : TowerInvariant height s)
    (upper : 0 < level) (building : s.handshake.finished = false) : s.marked level = false := by
  cases hm : s.marked level with
  | false => rfl
  | true => have done := inv.upperQuiescent level upper hm; simp [building] at done

end Starfish.SkipList
