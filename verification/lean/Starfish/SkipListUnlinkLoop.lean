import Starfish.SkipListPaths

/-!
# unlink_at_level with intervening writes

Each transition consumes one observation, a CAS, or a competing level
mutation. The reader can skip the greater-key exit and advance by identity
even past the target key. Both modes use the frozen successor. The only sentinel
is HEAD, so the successor-sentinel exits 3 and 8 are outside this model.
-/

namespace Starfish.SkipList.Routing
open Starfish.SortedList.CAS

/-- The effect of a successful bypass, including the ghost chain. -/
structure Bypass (d : Directory) (s t : State) (thread p id : Nat) (v : Record) : Prop where
  move : Move d none s t
  success : (execute s.heap
    ⟨thread, p, ⟨some id, .live⟩, ⟨v.next.ptr, .live⟩⟩).2 = .success
  effect : t.heap = (execute s.heap
    ⟨thread, p, ⟨some id, .live⟩, ⟨v.next.ptr, .live⟩⟩).1

theorem bypass_enabled {d s thread p id v} (valid : Valid d s)
    (observed : s.heap id = some v) (dead : v.next.tag ≠ .live)
    (won : (execute s.heap ⟨thread, p, ⟨some id, .live⟩, ⟨v.next.ptr, .live⟩⟩).2 = .success) :
    ∃ t, Bypass d s t thread p id v := by
  have allocated : ∃ r, s.heap p = some r := by
    cases hp : s.heap p with
    | none => simp [execute, hp] at won
    | some r => exact ⟨r, rfl⟩
  obtain ⟨t, move, effect, _⟩ :=
    successful_snip valid allocated ⟨v, observed, rfl, dead⟩ won
  exact ⟨t, move, won, effect⟩

theorem bypass_removed {d s t thread p id v} (valid : Valid d s)
    (observed : s.heap id = some v) (dead : v.next.tag ≠ .live)
    (win : Bypass d s t thread p id v) : id ∉ t.chain.map Cell.id := by
  have allocated : ∃ r, s.heap p = some r := by
    have won := win.success
    cases hp : s.heap p with
    | none => simp [execute, hp] at won
    | some r => exact ⟨r, rfl⟩
  exact bypass_absent valid win.move allocated ⟨v, observed, rfl, dead⟩ win.success win.effect

inductive UnlinkPC where
  | load (pred : Nat)
  | inspect (pred : Nat) (ptr : Option Nat) (failed : Bool)
  | attempt (pred curr : Nat) (victim : Record)
  | recover
  | done (reason : Nat)
  deriving DecidableEq, Repr

def onMismatch (target p curr : Nat) (v : Record) (actual : Word) : UnlinkPC :=
  if curr ≠ target then .load p
  else if actual.tag ≠ .live then .recover
  else if actual.ptr = v.next.ptr then .done 6
  else .inspect p actual.ptr true

/-- Recovery reads higher cached predecessors, stopping at HEAD or the
first unfilled slot. `usable` records each height and liveness test. -/
def recover (usable : Nat → Bool) : List (Option Nat) → Nat
  | [] | none :: _ | some 0 :: _ => 0
  | some (p + 1) :: rest => if usable (p + 1) then p + 1 else recover usable rest

def Cache (d : Directory) (k : Nat) (xs : List (Option Nat)) : Prop :=
  ∀ p, some p ∈ xs → Below d k p

theorem recover_below {d k xs} (head : d 0 = none) (cache : Cache d k xs)
    (usable : Nat → Bool) : Below d k (recover usable xs) := by
  have root : Below d k 0 := by simp [Below, head, rankKey]
  induction xs with
  | nil => exact root
  | cons x xs ih =>
    cases x with
    | none => exact root
    | some p =>
      cases p with
      | zero => exact root
      | succ p =>
        simp only [recover]
        split
        · exact cache _ (by simp)
        · exact ih (fun q h => cache q (by simp [h]))

inductive UnlinkStep (d : Directory) (target k thread : Nat) (cache : List (Option Nat)) :
    State → UnlinkPC → Option Nat → State → UnlinkPC → Prop where
  | interfere {s t label pc} (move : Move d label s t) :
      UnlinkStep d target k thread cache s pc label t pc
  | clean {s : State} {p r} (read : s.heap p = some r) (live : r.next.tag = .live) :
      UnlinkStep d target k thread cache s (.load p) none s (.inspect p r.next.ptr false)
  /-- The clean load already points to the frozen successor. An unpublished
  slot has no heap record in this model, so its private bits are irrelevant. -/
  | successor {s : State} {p r curr} (read : s.heap p = some r) (live : r.next.tag = .live)
      (edge : r.next.ptr = some curr)
      (same : ∀ v, s.heap target = some v → v.next.ptr = some curr) :
      UnlinkStep d target k thread cache s (.load p) none s (.done 5)
  | frozen {s : State} {p r} (read : s.heap p = some r) (dead : r.next.tag ≠ .live) :
      UnlinkStep d target k thread cache s (.load p) none s .recover
  | retry {s} (usable : Nat → Bool) :
      UnlinkStep d target k thread cache s .recover none s (.load (recover usable cache))
  | endOfList {s p failed} :
      UnlinkStep d target k thread cache s (.inspect p none failed) none s
        (.done (if failed then 7 else 2))
  | greater {s p curr failed} (other : curr ≠ target) (gt : k + 1 < rankKey (d curr)) :
      UnlinkStep d target k thread cache s (.inspect p (some curr) failed) none s
        (.done (if failed then 9 else 4))
  | advance {s : State} {p curr failed c} (other : curr ≠ target)
      (read : s.heap curr = some c) (live : c.next.tag = .live) :
      UnlinkStep d target k thread cache s (.inspect p (some curr) failed) none s (.load curr)
  | save {s : State} {p curr failed v}
      (read : s.heap curr = some v) (helper : curr ≠ target → v.next.tag ≠ .live) :
      UnlinkStep d target k thread cache s (.inspect p (some curr) failed) none s (.attempt p curr v)
  | win {s t p curr v} (cas : Bypass d s t thread p curr v) :
      UnlinkStep d target k thread cache s (.attempt p curr v) none t
        (if curr = target then .done 1 else .load p)
  | lose {s : State} {p curr v actual}
      (lost : (execute s.heap ⟨thread, p, ⟨some curr, .live⟩, ⟨v.next.ptr, .live⟩⟩).2 =
        .mismatch actual) :
      UnlinkStep d target k thread cache s (.attempt p curr v) none s
        (onMismatch target p curr v actual)

def UnlinkSafe (d : Directory) (target k : Nat) (s : State) : UnlinkPC → Prop
  | .load p => Cursor d k target s p
  | .inspect p ptr _ => Cursor d k target s p ∧ Ahead d k target s ptr
  | .attempt p curr v => Cursor d k target s p ∧ s.heap curr = some v ∧ v.next.tag ≠ .live
  | .recover => True
  | .done _ => target ∉ s.chain.map Cell.id

theorem unlink_move {d target k thread cache s pc label t pc'}
    (step : UnlinkStep d target k thread cache s pc label t pc') : Move d label s t := by
  cases step with
  | interfere move => exact move
  | win cas => exact cas.move
  | _ => exact .idle _

theorem unlink_safe {d target k thread cache s pc label t pc'}
    (step : UnlinkStep d target k thread cache s pc label t pc')
    (head : d 0 = none) (name : d target = some k) (cached : Cache d k cache)
    (quiet : label ≠ some target) (valid : Valid d s)
    (marked : ∀ v, s.heap target = some v → v.next.tag ≠ .live)
    (safe : UnlinkSafe d target k s pc) :
    UnlinkSafe d target k t pc' := by
  cases step with
  | @interfere t label pc move =>
    cases pc with
    | load => exact cursor_step move quiet valid safe
    | inspect => exact ⟨cursor_step move quiet valid safe.1, ahead_step move quiet valid safe.2⟩
    | attempt =>
      obtain ⟨_, now, _, frozen⟩ := move_preserves move valid.represented _ _ safe.2.1
      rw [frozen safe.2.2] at now
      exact ⟨cursor_step move quiet valid safe.1, now, safe.2.2⟩
    | recover => trivial
    | done => exact fun kept => safe (move_no_resurrection move quiet kept)
  | clean read live => exact ⟨safe, observe valid name safe read live⟩
  | successor read live edge same =>
    cases victim : s.heap target with
    | some v =>
      exact replacement_absent valid name safe read live victim (edge.trans (same v victim).symm)
    | none =>
      intro kept
      obtain ⟨c, hc, cid⟩ := List.mem_map.mp kept
      exact represents_fresh _ _ valid.represented target victim c hc cid
  | frozen => trivial
  | retry usable => exact .inl (recover_below head cached usable)
  | endOfList =>
    intro kept
    obtain ⟨_, _, eq, _⟩ := safe.2 kept
    contradiction
  | greater other gt =>
    intro kept
    obtain ⟨_, _, eq, le⟩ := safe.2 kept
    cases eq
    omega
  | advance other _ _ => exact .inr ⟨other, fun kept => (safe.2 kept).1⟩
  | @save p curr failed v read helper =>
    refine ⟨safe.1, read, ?_⟩
    by_cases eq : curr = target
    · subst curr; exact marked v read
    · exact helper eq
  | win cas =>
    split
    next eq => subst_vars; exact bypass_removed valid safe.2.1 safe.2.2 cas
    next => exact cursor_step cas.move (by simp) valid safe.1
  | @lose p curr v actual lost =>
    unfold onMismatch
    split
    · exact safe.1
    next same =>
      have eq := Decidable.not_not.mp same
      subst curr
      split
      · trivial
      next clean =>
        have live := Decidable.not_not.mp clean
        obtain ⟨r, read, word⟩ : ∃ r, s.heap p = some r ∧ r.next = actual := by
          cases hr : s.heap p with
          | none => simp [execute, hr] at lost
          | some r =>
            refine ⟨r, rfl, ?_⟩
            simp [execute, hr] at lost
            split at lost <;> simp_all
        subst actual
        split
        next same => exact replacement_absent valid name safe.1 read live safe.2.1 same
        next => exact ⟨safe.1, observe valid name safe.1 read live⟩

end Starfish.SkipList.Routing
