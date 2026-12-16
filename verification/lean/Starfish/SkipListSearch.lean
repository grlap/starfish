import Starfish.SkipListUnlinkLoop
import Starfish.SkipListProjection
import Starfish.SkipListResolve

/-!
# Descending search with saved predecessors

The level counter, cache, candidate and saved word correspond to
find_position and find_node_internal. A successful hit is witnessed at
the candidate load. Absence can be witnessed earlier at the predecessor
load or the helping CAS, even if that predecessor has since died.
-/

namespace Starfish.SkipList.Search

open Starfish.SortedList.CAS
open Routing (Directory Cache Bypass)
open Projection (BottomUp LowerSlots lower_move no_publication)

abbrev Preds := List (Option Nat)

inductive PC where
  | enter (level pred : Nat) (cache : Preds)
  | load (level pred : Nat) (cache : Preds)
  | recover (level : Nat) (cache : Preds)
  | scan (level pred : Nat) (curr : Option Nat) (cache : Preds)
  | help (level pred curr : Nat) (saved : Record) (cache : Preds)
  | done (curr : Option Nat) (cache : Preds)

def descend (level p : Nat) (curr : Option Nat) (cache : Preds) : PC :=
  match level with
  | 0 => .done curr (some p :: cache)
  | l + 1 => .enter l p (some p :: cache)

def Boundary (d : Directory) (k : Nat) (curr : Option Nat) : Prop :=
  ∀ id, curr = some id → k + 1 < rankKey (d id)

/-- The real branch checks the height and clean word of the hint.
The key comparison alone suffices for the lower-bound argument. -/
inductive Tick (d : Directory) (height k thread : Nat) : Levels → PC → Levels → PC → Prop where
  | interference {ls : Levels} {l pc t label} (inside : l < height)
      (move : Routing.Move d label (ls l) t) (order : BottomUp ls l label) :
      Tick d height k thread ls pc (replaceLevel ls l t) pc
  | plain {ls l p ps} : Tick d height k thread ls (.enter l p ps) ls (.load l p ps)
  | hint {ls : Levels} {l p ps h r capacity}
      (fits : l < capacity) (ahead : rankKey (d p) < rankKey (d h))
      (below : rankKey (d h) < k + 1)
      (observed : (ls l).heap h = some r) (live : r.next.tag = .live) :
      Tick d height k thread ls (.enter l p ps) ls (.load l h ps)
  | clean {ls : Levels} {l p ps r} (read : (ls l).heap p = some r) (live : r.next.tag = .live) :
      Tick d height k thread ls (.load l p ps) ls (.scan l p r.next.ptr ps)
  | stale {ls : Levels} {l p ps r} (read : (ls l).heap p = some r) (dead : r.next.tag ≠ .live) :
      Tick d height k thread ls (.load l p ps) ls (.recover l ps)
  | retry {ls l ps} (usable : Nat → Bool) :
      Tick d height k thread ls (.recover l ps) ls (.load l (Routing.recover usable ps) ps)
  | advance {ls : Levels} {l p ps curr r}
      (read : (ls l).heap curr = some r) (live : r.next.tag = .live)
      (less : rankKey r.key < k + 1) :
      Tick d height k thread ls (.scan l p (some curr) ps) ls (.scan l curr r.next.ptr ps)
  | save {ls : Levels} {l p ps curr r}
      (read : (ls l).heap curr = some r) (marked : r.next.tag ≠ .live) :
      Tick d height k thread ls (.scan l p (some curr) ps) ls (.help l p curr r ps)
  | snip {ls : Levels} {l p ps curr r t}
      (won : Bypass d (ls l) t thread p curr r) :
      Tick d height k thread ls (.help l p curr r ps) (replaceLevel ls l t)
        (.scan l p r.next.ptr ps)
  | lose {ls : Levels} {l p ps curr r}
      (failed : (execute (ls l).heap
        ⟨thread, p, ⟨some curr, .live⟩, ⟨r.next.ptr, .live⟩⟩).2 ≠ .success) :
      Tick d height k thread ls (.help l p curr r ps) ls (.recover l ps)
  | atEnd {ls l p ps} : Tick d height k thread ls (.scan l p none ps) ls (descend l p none ps)
  | stop {ls : Levels} {l p ps curr r}
      (read : (ls l).heap curr = some r) (live : r.next.tag = .live)
      (ge : k + 1 ≤ rankKey r.key) :
      Tick d height k thread ls (.scan l p (some curr) ps) ls (descend l p (some curr) ps)

/-- History is stored most recent first. The cache is ordered bottom up
over the levels already visited, just like preds[level+1..top]. -/
inductive Run (d : Directory) (height k thread : Nat) :
    List Levels → Levels → PC → Prop where
  | start {ls top} (valid : AllValid d height ls) (lower : LowerSlots height ls)
      (inside : top < height) :
      Run d height k thread [ls] ls (.enter top 0 [])
  | next {history ls pc ls' pc'} (run : Run d height k thread history ls pc)
      (tick : Tick d height k thread ls pc ls' pc') :
      Run d height k thread (ls' :: history) ls' pc'

def Edge (history : List Levels) (l p : Nat) (ptr : Option Nat) : Prop :=
  ∃ ls ∈ history, ∃ r, (ls l).heap p = some r ∧ r.next = ⟨ptr, .live⟩

def Result (d : Directory) (k : Nat) (history : List Levels) (ptr : Option Nat) : Prop :=
  (Boundary d k ptr ∧ ∃ ls ∈ history, ∀ id, d id = some k → id ∉ (ls 0).chain.map Cell.id) ∨
  (∃ id, ptr = some id ∧ d id = some k ∧
    ∃ ls ∈ history, ∃ r, (ls 0).heap id = some r ∧ r.next.tag = .live ∧ r.key = some k)

def Facts (d : Directory) (height k : Nat) (history : List Levels) (ls : Levels) : PC → Prop
  | .enter l p ps | .load l p ps => l < height ∧ Routing.Below d k p ∧ Cache d k ps
  | .recover l ps => l < height ∧ Cache d k ps
  | .scan l p curr ps => l < height ∧ Routing.Below d k p ∧ Cache d k ps ∧ Edge history l p curr
  | .help l p curr r ps => l < height ∧ Routing.Below d k p ∧ Cache d k ps ∧
      (ls l).heap curr = some r ∧ r.next.tag ≠ .live
  | .done curr ps => Cache d k ps ∧ Result d k history curr

theorem edge_absence {d height k history p ptr}
    (valid : ∀ ls ∈ history, AllValid d height ls) (inside : 0 < height)
    (below : Routing.Below d k p) (edge : Edge history 0 p ptr) (boundary : Boundary d k ptr) :
    ∃ ls ∈ history, ∀ id, d id = some k → id ∉ (ls 0).chain.map Cell.id := by
  obtain ⟨ls, mem, r, read, word⟩ := edge
  have ok := valid ls mem 0 inside
  have small : ¬rankKey r.key ≥ k + 1 :=
    Nat.not_le_of_gt (by rw [ok.keys _ _ read]; exact below)
  refine ⟨ls, mem, fun id key => Routing.absence_probe_sound ok key (pred := p) ?_⟩
  cases ptr with
  | none => simp [Routing.absenceProbe, read, word, small]
  | some j =>
    obtain ⟨xs, c, ys, chain, _, _, _, tail⟩ :=
      matching_window _ _ _ _ ok.represented ok.live read word rfl
    have rep := ((represents_append _ xs (c :: ys) none).mp (chain ▸ ok.represented)).2.2
    obtain ⟨v, hv⟩ := represented_first_allocated _ _ rep j tail
    have greater : k + 1 < rankKey v.key := by rw [ok.keys _ _ hv]; exact boundary j rfl
    simp [Routing.absenceProbe, read, word, small, hv, greater]

theorem snip_edge {d s t thread p curr r} (won : Bypass d s t thread p curr r) :
    ∃ v, t.heap p = some v ∧ v.next = ⟨r.next.ptr, .live⟩ := by
  have ok := won.success
  cases hp : s.heap p with
  | none => simp [execute, hp] at ok
  | some old =>
    have eq : old.next = ⟨some curr, .live⟩ := by
      by_cases eq : old.next = ⟨some curr, .live⟩
      · exact eq
      · simp [execute, hp, eq] at ok
    exact ⟨{ old with next := ⟨r.next.ptr, .live⟩ }, by
      rw [won.effect]
      simp [execute, hp, eq, write], rfl⟩

theorem push {d k p ps} (below : Routing.Below d k p) (cache : Cache d k ps) :
    Cache d k (some p :: ps) := by
  intro q h
  rcases List.mem_cons.mp h with eq | old
  · cases eq
    exact below
  exact cache q old

theorem carry {d height k history ls pc ls'}
    (facts : Facts d height k history ls pc)
    (persist : ∀ l, l < height → Preserves (ls l).heap (ls' l).heap) :
    Facts d height k (ls' :: history) ls' pc := by
  cases pc with
  | scan =>
    obtain ⟨i, b, c, old, mem, read⟩ := facts
    exact ⟨i, b, c, old, List.mem_cons_of_mem _ mem, read⟩
  | @help l p curr r ps =>
    obtain ⟨i, b, c, read, marked⟩ := facts
    obtain ⟨_, now, _, frozen⟩ := persist l i curr r read
    rw [frozen marked] at now
    exact ⟨i, b, c, now, marked⟩
  | done =>
    refine ⟨facts.1, ?_⟩
    rcases facts.2 with ⟨boundary, old, mem, absent⟩ | ⟨id, ptr, key, old, mem, hit⟩
    · exact .inl ⟨boundary, old, .tail _ mem, absent⟩
    · exact .inr ⟨id, ptr, key, old, .tail _ mem, hit⟩
  | _ => exact facts

theorem tick_safe {d height k thread history ls pc ls' pc'}
    (tick : Tick d height k thread ls pc ls' pc') (head : d 0 = none)
    (valid : AllValid d height ls) (past : ∀ levelMap ∈ history, AllValid d height levelMap)
    (facts : Facts d height k history ls pc) :
    AllValid d height ls' ∧ Facts d height k (ls' :: history) ls' pc' := by
  cases tick with
  | @interference l pc t label inside move _ =>
    refine ⟨level_move_valid valid inside move, carry facts ?_⟩
    intro j _
    by_cases eq : j = l
    · simpa [replaceLevel, eq] using Routing.move_preserves move (valid l inside).represented
    · simpa [replaceLevel, eq] using preserves_refl (ls j).heap
  | plain => exact ⟨valid, facts⟩
  | hint _ _ below _ _ => exact ⟨valid, facts.1, below, facts.2.2⟩
  | clean read live =>
    exact ⟨valid, facts.1, facts.2.1, facts.2.2, ls, .head _, _, read, by rw [← live]⟩
  | stale => exact ⟨valid, facts.1, facts.2.2⟩
  | retry usable =>
    exact ⟨valid, facts.1, Routing.recover_below head facts.2 usable, facts.2⟩
  | @advance l p ps curr r read live less =>
    rw [(valid l facts.1).keys _ _ read] at less
    exact ⟨valid, facts.1, less, facts.2.2.1, ls, .head _, r, read, by rw [← live]⟩
  | save read dead =>
    exact ⟨valid, facts.1, facts.2.1, facts.2.2.1, read, dead⟩
  | @snip l p ps curr r t won =>
    refine ⟨level_move_valid valid facts.1 won.move, facts.1, facts.2.1, facts.2.2.1,
      replaceLevel ls l t, .head _, ?_⟩
    simpa [replaceLevel] using snip_edge won
  | lose => exact ⟨valid, facts.1, facts.2.2.1⟩
  | @atEnd l p ps =>
    have cache := push facts.2.1 facts.2.2.1
    cases l with
    | succ l => exact ⟨valid, Nat.lt_trans (Nat.lt_succ_self l) facts.1, facts.2.1, cache⟩
    | zero =>
      have boundary : Boundary d k none := by simp [Boundary]
      obtain ⟨old, mem, absent⟩ := edge_absence past facts.1 facts.2.1 facts.2.2.2 boundary
      exact ⟨valid, cache, .inl ⟨boundary, old, .tail _ mem, absent⟩⟩
  | @stop l p ps curr r read live ge =>
    have cache := push facts.2.1 facts.2.2.1
    cases l with
    | succ l => exact ⟨valid, Nat.lt_trans (Nat.lt_succ_self l) facts.1, facts.2.1, cache⟩
    | zero =>
      refine ⟨valid, cache, ?_⟩
      have named := (valid 0 facts.1).keys _ _ read
      by_cases gt : k + 1 < rankKey r.key
      · have boundary : Boundary d k (some curr) := by
          intro j eq
          cases eq
          rwa [← named]
        obtain ⟨old, mem, absent⟩ := edge_absence past facts.1 facts.2.1 facts.2.2.2 boundary
        exact .inl ⟨boundary, old, .tail _ mem, absent⟩
      · have name : r.key = some k := by
          cases hk : r.key <;> simp [hk, rankKey] at ge gt ⊢ <;> omega
        exact .inr ⟨curr, rfl, named.symm.trans name, ls, .head _, r, read, live, name⟩

theorem run_safe {d height k thread history ls pc}
    (run : Run d height k thread history ls pc) (head : d 0 = none) :
    AllValid d height ls ∧ (∀ snap ∈ history, AllValid d height snap) ∧
      Facts d height k history ls pc := by
  induction run with
  | start valid _ inside =>
    exact ⟨valid, by simpa, inside, by simp [Routing.Below, head, rankKey],
      by simp [Cache]⟩
  | next run tick ih =>
    obtain ⟨ok, facts⟩ := tick_safe tick head ih.1 ih.2.1 ih.2.2
    refine ⟨ok, ?_, facts⟩
    intro snap mem
    rcases List.mem_cons.mp mem with eq | prev
    · exact eq.symm ▸ ok
    · exact ih.2.1 snap prev

/-- Both interference and a searcher's own snips retain lower records
throughout the search, including in snapshots used for an earlier miss. -/
theorem run_lower {d height k thread history ls pc}
    (run : Run d height k thread history ls pc) (head : d 0 = none) :
    LowerSlots height ls ∧ ∀ snap ∈ history, LowerSlots height snap := by
  induction run with
  | start _ lower _ => exact ⟨lower, by simpa⟩
  | @next history ls pc ls' pc' run tick ih =>
    have ok := run_safe run head
    suffices next : LowerSlots height ls' by
      exact ⟨next, fun s h => (List.mem_cons.mp h).elim
        (fun eq => eq.symm ▸ next) (ih.2 s)⟩
    cases tick with
    | interference inside move order => exact lower_move ok.1 ih.1 inside move order
    | snip won => exact lower_move ok.1 ih.1 ok.2.2.1 won.move (no_publication _ _)
    | _ => exact ih.1

/-- Starting at any chosen top, including a truncated tower, every
return has a valid predecessor cache and a level-zero witness. -/
theorem search_result {d height k thread history ls curr ps}
    (run : Run d height k thread history ls (.done curr ps)) (head : d 0 = none) :
    Cache d k ps ∧ Result d k history curr := (run_safe run head).2.2

end Starfish.SkipList.Search
