import Starfish.SortedListCAS

/-!
# Per-level heap projection of a skip list

Each level projects node.next[level] onto the existing heap/chain relation.
This deliberately does not assert that an upper-level live routing node is a
live member at level zero: deferred physical deletion violates that assertion.
`SkipListCleanup` adds a shared key directory and interference-stable cleanup
certificates. Complete source traversal refinement remains an obligation.
-/

namespace Starfish.SkipList

open Starfish.SortedList

abbrev Levels := Nat → CAS.State

def Represented (levels : Levels) (height : Nat) : Prop :=
  ∀ level < height, CAS.Represents (levels level).heap (levels level).chain none

def TowerReachable (levels : Levels) (height id : Nat) : Prop :=
  ∃ level < height, CAS.Reachable (levels level).heap (CAS.first (levels level).chain) id

def replaceLevel (levels : Levels) (level : Nat) (state : CAS.State) : Levels :=
  fun other => if other = level then state else levels other

theorem tower_unreachable_iff (levels : Levels) (height id : Nat)
    (rep : Represented levels height) :
    ¬TowerReachable levels height id ↔ ∀ level < height, id ∉ (levels level).chain.map CAS.Cell.id := by
  constructor
  · intro absent level inside member
    exact absent ⟨level, inside, (CAS.reachable_iff_mem _ _ _ (rep level inside)).mpr member⟩
  · intro absent ⟨level, inside, path⟩
    exact absent level inside ((CAS.reachable_iff_mem _ _ _ (rep level inside)).mp path)

/-- A validated local splice changes only one routing level. It cannot justify
retirement by itself while another level still reaches the victim. -/
theorem snip_one_level (levels : Levels) (height level : Nat)
    (before after : List CAS.Cell) (pred victim : CAS.Cell)
    (rep : Represented levels height) (inside : level < height)
    (window : (levels level).chain = before ++ pred :: victim :: after) :
    let next := replaceLevel levels level
      ⟨CAS.unlinkHeap (levels level).heap pred after, before ++ pred :: after⟩
    Represented next height ∧
    ¬CAS.Reachable (next level).heap (CAS.first (next level).chain) victim.id ∧
    (∀ other, other ≠ level → next other = levels other) := by
  dsimp only
  have current : CAS.Represents (levels level).heap (before ++ pred :: victim :: after) none :=
    window ▸ rep level inside
  have focus := CAS.represents_focus (levels level).heap before (victim :: after) pred current
  have frame : ∀ c ∈ before ++ after, c.id ≠ pred.id := by
    intro c hc
    apply focus c
    simp only [List.mem_append, List.mem_cons] at *
    grind
  refine ⟨?_, ?_, ?_⟩
  · intro other bounds
    by_cases eq : other = level
    · simpa [replaceLevel, eq] using CAS.unlink_represents (levels level).heap before after pred victim current frame
    · simpa [replaceLevel, eq] using rep other bounds
  · simpa [replaceLevel] using CAS.unlinked_unreachable (levels level).heap before after pred victim current
  · intro other different; simp [replaceLevel, different]

/-- Once every represented level excludes the identity, the tower is no longer
root-reachable. Quiescence is separately needed to prevent a later publication. -/
theorem final_snip_unreachable (levels : Levels) (height level : Nat)
    (before after : List CAS.Cell) (pred victim : CAS.Cell)
    (rep : Represented levels height) (inside : level < height)
    (window : (levels level).chain = before ++ pred :: victim :: after)
    (otherLevels : ∀ other < height, other ≠ level →
      ¬CAS.Reachable (levels other).heap (CAS.first (levels other).chain) victim.id) :
    ¬TowerReachable (replaceLevel levels level
      ⟨CAS.unlinkHeap (levels level).heap pred after, before ++ pred :: after⟩) height victim.id := by
  have snip := snip_one_level levels height level before after pred victim rep inside window
  intro ⟨other, bounds, path⟩
  by_cases eq : other = level
  · subst other; exact snip.2.1 path
  · rw [snip.2.2 other eq] at path
    exact otherLevels other bounds eq path

end Starfish.SkipList

