import Starfish.SkipListProjection

/-!
# From level-zero publication to the unique cleanup continuation

The only writer of a new upper slot is the running builder. It can
publish even after the base mark, but never after the completion swap.
The earlier of notification and completion can be delayed arbitrarily.
-/

namespace Starfish.SkipList.Projection
open Starfish.SortedList.CAS
open Routing (Directory)

inductive Build (d : Directory) (height id : Nat) : Levels → Handshake → Prop where
  | start {ls : Levels} {r}
      (positive : 0 < height) (valid : AllValid d height ls) (lower : LowerSlots height ls)
      (published : (ls 0).heap id = some r) (clean : r.next.tag = .live)
      (privateSlots : ∀ l, 0 < l → l < height → (ls l).heap id = none) :
      Build d height id ls {}
  | edit {ls sig l label t} (prev : Build d height id ls sig) (inside : l < height)
      (move : Routing.Move d label (ls l) t)
      (order : BottomUp ls l label)
      (builder : PublishOK sig id l label)
      (beforeCleanup : 0 < l → ¬Turns id (ls l) t) :
      Build d height id (replaceLevel ls l t) sig
  | complete {ls sig} (prev : Build d height id ls sig) (once : sig.finished = false) :
      Build d height id ls (finish sig)
  | signal {ls sig r} (prev : Build d height id ls sig) (positive : 0 < height)
      (observed : (ls 0).heap id = some r) (marked : r.next.tag ≠ .live)
      (once : sig.notified = false) :
      Build d height id ls (notify sig)

theorem append_run {height a b c} (firstRun : TowerRun height a b)
    (second : TowerRun height b c) : TowerRun height a c := by
  induction firstRun with
  | done => exact second
  | next step _ ih => exact .next step (ih second)

theorem build_projects {d height id ls sig} (build : Build d height id ls sig) :
    ∃ w, TowerRun height {} w ∧ Match d height id ls w ∧ w.handshake = sig ∧
      w.retirements = 0 := by
  induction build with
  | @start ls r positive valid lower published clean privateSlots =>
    refine ⟨{}, .done _, ⟨valid, lower, initial_tower height positive, ?_⟩, rfl, rfl⟩
    intro l inside
    cases l with
    | zero =>
      obtain ⟨c, mem, cid⟩ := (valid 0 inside).live id r published clean
      have kept : id ∈ (ls 0).chain.map Cell.id := List.mem_map.mpr ⟨c, mem, cid⟩
      simp [Slot, kept, published, clean]
    | succ l =>
      have absent := privateSlots (l + 1) (by omega) inside
      have missing : id ∉ (ls (l + 1)).chain.map Cell.id := by
        intro mem
        obtain ⟨c, hc, cid⟩ := List.mem_map.mp mem
        exact represents_fresh _ _ (valid _ inside).represented id absent c hc cid
      simp [Slot, missing, absent]
  | edit prev inside move order builder noUpper ih =>
    obtain ⟨w, run, ok, hs, zero⟩ := ih
    obtain ⟨u, step, same, tickets, next⟩ := project_move ok inside move order
      (by rwa [hs]) (fun upper turn => False.elim (noUpper upper turn))
    have count := next.ownership.conservation
    rw [tickets, same, ← ok.ownership.conservation, zero] at count
    exact ⟨u, append_run run (.next step (.done _)), next, same.trans hs, by omega⟩
  | complete prev once ih =>
    obtain ⟨w, run, ok, hs, zero⟩ := ih
    have step := TowerStep.finish (height := height) w (by rwa [hs])
    exact ⟨finishTower w, append_run run (.next step (.done _)),
      ⟨ok.valid, ok.lower, tower_step_invariant step ok.ownership, ok.slots⟩, congrArg finish hs, zero⟩
  | signal prev positive read marked once ih =>
    obtain ⟨w, run, ok, hs, zero⟩ := ih
    have step := TowerStep.notify (height := height) w
      (((ok.slots 0 positive).2 _ read).mpr marked) (by rwa [hs])
    exact ⟨notifyTower w, append_run run (.next step (.done _)),
      ⟨ok.valid, ok.lower, tower_step_invariant step ok.ownership, ok.slots⟩, congrArg notify hs, zero⟩

/-- A ghost witness shared by every level while physical_delete runs. -/
structure Owned (d : Directory) (height id : Nat) (sig : Handshake) (actor : Owner)
    (ls : Levels) (w : Tower) : Prop extends Match d height id ls w where
  same : w.handshake = sig
  ticket : w.tickets = [actor]

theorem ready {d height id ls sig} (build : Build d height id ls sig)
    (completed : sig.finished = true) (notified : sig.notified = true) :
    ∃ w actor, TowerRun height {} w ∧ Owned d height id sig actor ls w := by
  obtain ⟨w, run, ok, same, zero⟩ := build_projects build
  have count := cleanup_conservation ok.ownership (by rwa [same]) (by rwa [same])
  rw [zero, Nat.zero_add] at count
  obtain ⟨actor, ticket⟩ := List.length_eq_one_iff.mp count
  exact ⟨w, actor, run, ok, same, ticket⟩

/-- A cleanup ticket and the source publication rule exclude publication
of the target, including any unfinished levels of a partial tower. -/
theorem owner_quiet {d height id sig actor ls w l label}
    (ok : Owned d height id sig actor ls w) (builder : PublishOK sig id l label) :
    label ≠ some id := by
  intro fresh
  have done := (ticket_quiescent ok.ownership (owner := actor) (by simp [ok.ticket])).1
  rw [ok.same, (builder fresh).2] at done
  contradiction

theorem owner_move {d height id sig actor ls w l label t}
    (ok : Owned d height id sig actor ls w) (inside : l < height)
    (move : Routing.Move d label (ls l) t) (order : BottomUp ls l label)
    (builder : PublishOK sig id l label) :
    ∃ u, TowerStep height w u ∧ Owned d height id sig actor (replaceLevel ls l t) u := by
  obtain ⟨u, step, same, tickets, next⟩ := project_move ok.toMatch inside move order
    (by rwa [ok.same]) (fun _ _ => ⟨actor, by simp [ok.ticket]⟩)
  exact ⟨u, step, next, same.trans ok.same, tickets.trans ok.ticket⟩

end Starfish.SkipList.Projection
