import Starfish.SkipListPaths

/-!
# One allocation projected from the routing heaps into the tower protocol

Classify the effect of each routing move on a selected identity. Derive
the corresponding tower step from the heap change and source permissions.
The lifecycle flags are ghost state, never inputs to a successful snip.
-/

namespace Starfish.SkipList.Projection
open Starfish.SortedList.CAS
open Routing (Directory)

def Turns (id : Nat) (s t : State) : Prop :=
  ∃ r v, s.heap id = some r ∧ t.heap id = some v ∧ r.next.tag = .live ∧ v.next.tag ≠ .live

def PublishOK (sig : Handshake) (id level : Nat) (label : Option Nat) : Prop :=
  label = some id → 0 < level ∧ sig.finished = false

/-- A descent can still read a frozen, detached slot. The record must
exist at every lower level, even when the identity is no longer a member. -/
def LowerSlots (height : Nat) (ls : Levels) : Prop :=
  ∀ l < height, ∀ id r, (ls l).heap id = some r →
    ∀ j < l, ∃ v, (ls j).heap id = some v

/-- Only the identity published by this move needs a bottom-up check. -/
def BottomUp (ls : Levels) (l : Nat) (label : Option Nat) : Prop :=
  ∀ id, label = some id → ∀ j < l, ∃ v, (ls j).heap id = some v

theorem base_order (ls : Levels) (label : Option Nat) : BottomUp ls 0 label := by
  intro _ _ j lt
  omega

theorem no_publication (ls : Levels) (l : Nat) : BottomUp ls l none := by
  simp [BottomUp]

def Slot (id : Nat) (s : State) (linked marked : Bool) : Prop :=
  (linked = true ↔ id ∈ s.chain.map Cell.id) ∧
    ∀ r, s.heap id = some r → (marked = true ↔ r.next.tag ≠ .live)

structure Match (d : Directory) (height id : Nat) (ls : Levels) (w : Tower) : Prop where
  valid : AllValid d height ls
  lower : LowerSlots height ls
  ownership : TowerInvariant height w
  slots : ∀ l < height, Slot id (ls l) (w.linked l) (w.marked l)

theorem new_slot {d s t id} (move : Routing.Move d (some id) s t)
    (valid : Routing.Valid d s) :
    s.heap id = none ∧ ∃ r, t.heap id = some r ∧ r.next.tag = .live := by
  cases move with
  | publish h xs ys p f fresh pl fl key lo hi =>
    have ne := represents_fresh _ _ valid.represented f.id fresh p (by simp)
    exact ⟨fresh, encode f (first ys), by simp [insertHeap, write, Ne.symm ne], fl⟩
  | splice h xs ys v f k fresh vl vk fl fk named =>
    have ne := represents_fresh _ _ valid.represented f.id fresh v (by simp)
    exact ⟨fresh, encode f (first ys), by simp [updateHeap, write, Ne.symm ne], fl⟩

theorem remains_missing {d s t label id} (move : Routing.Move d label s t)
    (quiet : label ≠ some id) (valid : Routing.Valid d s) (absent : s.heap id = none) :
    t.heap id = none := by
  have other := represents_fresh _ _ valid.represented id absent
  cases move with
  | publish h xs ys p f =>
    have ne := other p (by simp)
    simp only [insertHeap, write] at *
    grind
  | mark h xs ys v =>
    have ne := other v (by simp)
    simp only [markHeap, write] at *
    grind
  | splice h xs ys v f =>
    have ne := other v (by simp)
    simp only [updateHeap, write] at *
    grind
  | snip h xs ys p v =>
    have ne := other p (by simp)
    simp only [unlinkHeap, write] at *
    grind
  | idle => exact absent

theorem lower_move {d height ls l label t}
    (valid : AllValid d height ls) (lower : LowerSlots height ls)
    (inside : l < height) (move : Routing.Move d label (ls l) t)
    (order : BottomUp ls l label) :
    LowerSlots height (replaceLevel ls l t) := by
  intro a bounds id r read b lt
  by_cases upper : a = l
  · subst a
    have old : ∃ v, (ls b).heap id = some v := by
      by_cases fresh : label = some id
      · exact order id fresh b lt
      cases before : (ls l).heap id with
      | some v => exact lower l inside id v before b lt
      | none =>
        have missing := remains_missing move fresh (valid l inside) before
        simp [replaceLevel, missing] at read
    simpa [replaceLevel, Nat.ne_of_lt lt] using old
  obtain ⟨v, before⟩ := lower a bounds id r (by simpa [replaceLevel, upper] using read) b lt
  by_cases bottom : b = l
  · subst b
    obtain ⟨w, after, _⟩ := Routing.move_preserves move (valid l inside).represented id v before
    exact ⟨w, by simpa [replaceLevel] using after⟩
  exact ⟨v, by simpa [replaceLevel, bottom] using before⟩

/-- Losing membership requires a pre-existing mark. This is the source
of the mark premise of TowerStep.snip. -/
theorem dropped_marked {d s t label id} (move : Routing.Move d label s t)
    (valid : Routing.Valid d s) (before : id ∈ s.chain.map Cell.id)
    (after : id ∉ t.chain.map Cell.id) :
    ∃ r, s.heap id = some r ∧ r.next.tag ≠ .live := by
  cases move with
  | snip h xs ys p v pl vm =>
    have same : id = v.id := by
      simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at before after
      grind
    subst id
    exact ⟨encode v (first ys), ((represents_append h xs (p :: v :: ys) none).mp
      valid.represented).2.2.1, vm⟩
  | idle => exact False.elim (after before)
  | _ =>
    simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at before after
    grind

theorem mark_unchanged {d s t label id linked marked} (move : Routing.Move d label s t)
    (quiet : label ≠ some id) (valid : Routing.Valid d s) (slot : Slot id s linked marked)
    (unchanged : ¬ Turns id s t) :
    ∀ v, t.heap id = some v → (marked = true ↔ v.next.tag ≠ .live) := by
  intro v now
  cases before : s.heap id with
  | none => rw [remains_missing move quiet valid before] at now; contradiction
  | some r =>
    rw [slot.2 r before]
    constructor
    · intro dead
      obtain ⟨_, later, _, freeze⟩ := Routing.move_preserves move valid.represented id r before
      rw [freeze dead, now] at later
      cases later
      exact dead
    · exact fun dead clean => unchanged ⟨r, v, before, now, clean, dead⟩

theorem local_projection {d height id ls w l t label}
    (ok : Match d height id ls w) (inside : l < height)
    (move : Routing.Move d label (ls l) t)
    (builder : PublishOK w.handshake id l label)
    (owner : 0 < l → Turns id (ls l) t → ∃ actor, actor ∈ w.tickets) :
    ∃ u, TowerStep height w u ∧ u.handshake = w.handshake ∧ u.tickets = w.tickets ∧
      Slot id t (u.linked l) (u.marked l) ∧
      ∀ j, j ≠ l → u.linked j = w.linked j ∧ u.marked j = w.marked j := by
  have valid := ok.valid l inside
  have slot := ok.slots l inside
  by_cases fresh : label = some id
  · obtain ⟨upper, building⟩ := builder fresh
    subst label
    obtain ⟨missing, r, read, live⟩ := new_slot move valid
    have unlinked : w.linked l = false := by
      have absent := represents_fresh _ _ valid.represented id missing
      cases eq : w.linked l with
      | false => rfl
      | true =>
        obtain ⟨c, mem, cid⟩ := List.mem_map.mp (slot.1.mp eq)
        exact False.elim (absent c mem cid)
    have clean := prepare_cannot_erase_mark ok.ownership upper building
    obtain ⟨c, mem, cid⟩ := (Routing.move_valid move valid).live id r read live
    have member : id ∈ t.chain.map Cell.id := List.mem_map.mpr ⟨c, mem, cid⟩
    refine ⟨_, .publish w l upper inside building unlinked, rfl, rfl, ?_, ?_⟩
    · simp [Slot, setLevel, member, clean, read, live]
    · intro j ne; simp [setLevel, ne]
  have kept := Routing.move_no_resurrection (target := id) move fresh
  by_cases lost : id ∈ (ls l).chain.map Cell.id ∧ id ∉ t.chain.map Cell.id
  · obtain ⟨r, read, dead⟩ := dropped_marked move valid lost.1 lost.2
    have marked := (slot.2 r read).mpr dead
    have unchanged : ¬Turns id (ls l) t := by
      rintro ⟨v, _, hv, _, clean, _⟩
      rw [read] at hv
      cases hv
      contradiction
    refine ⟨_, .snip w l inside marked, rfl, rfl, ⟨by simp [setLevel, lost.2],
      mark_unchanged move fresh valid slot unchanged⟩, ?_⟩
    intro j ne; simp [setLevel, ne]
  have same : w.linked l = true ↔ id ∈ t.chain.map Cell.id :=
    slot.1.trans ⟨fun prev => Classical.byContradiction (fun gone => lost ⟨prev, gone⟩), kept⟩
  by_cases changed : Turns id (ls l) t
  · have turn := changed
    obtain ⟨r, v, old, now, clean, dead⟩ := changed
    have mark : TowerStep height w { w with marked := setLevel w.marked l true } := by
      cases l with
      | zero =>
        apply TowerStep.markZero
        have h := slot.2 r old
        simp [clean] at h
        exact h
      | succ l =>
        obtain ⟨actor, ticket⟩ := owner (by omega) turn
        exact .markUpper w actor _ ticket (by omega) inside
    refine ⟨_, mark, rfl, rfl, ⟨same, by simp [setLevel, now, dead]⟩, ?_⟩
    intro j ne; simp [setLevel, ne]
  exact ⟨w, .stutter _, rfl, rfl, ⟨same, mark_unchanged move fresh valid slot changed⟩,
    fun _ _ => ⟨rfl, rfl⟩⟩

theorem project_move {d height id ls w l t label}
    (ok : Match d height id ls w) (inside : l < height)
    (move : Routing.Move d label (ls l) t)
    (order : BottomUp ls l label)
    (builder : PublishOK w.handshake id l label)
    (owner : 0 < l → Turns id (ls l) t → ∃ actor, actor ∈ w.tickets) :
    ∃ u, TowerStep height w u ∧ u.handshake = w.handshake ∧ u.tickets = w.tickets ∧
      Match d height id (replaceLevel ls l t) u := by
  obtain ⟨u, step, hs, tickets, here, other⟩ := local_projection ok inside move builder owner
  refine ⟨u, step, hs, tickets, level_move_valid ok.valid inside move,
    lower_move ok.valid ok.lower inside move order, tower_step_invariant step ok.ownership, ?_⟩
  intro j bounds
  by_cases eq : j = l
  · simpa [eq, replaceLevel] using here
  · simpa [replaceLevel, eq, (other j eq).1, (other j eq).2] using ok.slots j bounds

end Starfish.SkipList.Projection
