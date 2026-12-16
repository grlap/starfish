import Starfish.SkipListCount
import Starfish.SkipListEmpty
import Starfish.SkipListResolve

/-!
Concrete schedules starting with an empty map. A delayed inserter and an
overtaking remover leave the counter at zero with key 20 still present.
-/

namespace Starfish.SkipList.Map.Examples
open Starfish.SortedList.CAS

def ten : Cell := ⟨1, some 10, .live⟩
def twenty : Cell := ⟨2, some 20, .live⟩
def replacement : Cell := ⟨3, some 10, .live⟩

def stable : Snapshot :=
  ⟨⟨insertHeap initial.heap sentinel twenty [], [sentinel, twenty]⟩, put empty.slots 2 (some 200)⟩

def both : Snapshot :=
  ⟨⟨insertHeap stable.nodes.heap sentinel ten [twenty], [sentinel, ten, twenty]⟩,
    put stable.slots 1 (some 100)⟩

theorem delayed_insert (b) : Accounting b both 1 [1] := by
  have first : Move b (.edit 20 none (some 200)) empty stable :=
    .publish initial.heap empty.slots [] [] sentinel twenty 20 200 rfl rfl rfl rfl
      (by decide) (by simp)
  have paid : Accounting b stable 1 [] :=
    .pay (xs := []) (ys := []) (d := 1) (counter := 0) (.mutate .start first)
  have second : Move b (.edit 10 none (some 100)) stable both :=
    .publish stable.nodes.heap stable.slots [] [twenty] sentinel ten 10 100 rfl rfl rfl rfl
      (by decide) (by simp [rank, twenty, rankKey])
  exact .mutate paid second

def claimed : Snapshot := { both with slots := put both.slots 1 none }

def deleted (slots : Table) : Snapshot :=
  ⟨⟨markHeap both.nodes.heap ten [twenty], [sentinel, { ten with tag := .deleted }, twenty]⟩,
    slots⟩

def removed (b : Backend) : Snapshot :=
  match b with
  | .entry => claimed
  | .pair => deleted both.slots

/-- Both removal paths can charge their decrement before the corresponding
increment. The higher key remains present throughout these steps. -/
theorem counter_zero_with_live_key (b) :
    Accounting b (removed b) 0 [1] ∧ view (removed b) 20 = some 200 ∧
    Size (view (removed b)) 1 ∧ probe b (removed b) (removed b) (removed b) = none := by
  have step : Move b (.edit 10 (some 100) none) both (removed b) := by
    cases b with
    | entry => exact .value both 1 10 (encode ten (some 2)) 100 none rfl rfl rfl rfl
    | pair => exact .mark both.nodes.heap both.slots [sentinel] [twenty] ten 10 rfl rfl (by simp)
  have late : Accounting b (removed b) 0 [1] :=
    .pay (xs := []) (ys := [1]) (d := -1) (counter := 1) (.mutate (delayed_insert b) step)
  have paid : Accounting b (removed b) 1 [] :=
    .pay (xs := []) (ys := []) (d := 1) (counter := 0) late
  exact ⟨late, by cases b <;> rfl, settled_size paid, by cases b <;> rfl⟩

def afterHelp (slots : Table) : Snapshot :=
  ⟨⟨unlinkHeap (deleted slots).nodes.heap sentinel [twenty], [sentinel, twenty]⟩, slots⟩

theorem help_without_counting :
    Accounting .entry (afterHelp claimed.slots) 0 [1] ∧
    probe .entry both both claimed = none ∧
    probe .entry (afterHelp claimed.slots) (afterHelp claimed.slots) (afterHelp claimed.slots) =
      some false := by
  have mark : Move .entry (.edit 10 none none) claimed (deleted claimed.slots) :=
    .mark claimed.nodes.heap claimed.slots [sentinel] [twenty] ten 10 rfl rfl (fun _ => rfl)
  have snip : Move .entry .silent (deleted claimed.slots) (afterHelp claimed.slots) :=
    .snip (deleted claimed.slots).nodes.heap claimed.slots [] [twenty] sentinel
      { ten with tag := .deleted } rfl (by decide)
  exact ⟨.mutate (.mutate (counter_zero_with_live_key .entry).1 mark) snip, rfl, rfl⟩

def updated : Snapshot :=
  ⟨⟨updateHeap both.nodes.heap ten replacement [twenty],
    [sentinel, { ten with tag := .updated }, replacement, twenty]⟩, put both.slots 3 (some 101)⟩

def bypassed : Snapshot :=
  ⟨⟨unlinkHeap updated.nodes.heap sentinel [replacement, twenty], [sentinel, replacement, twenty]⟩,
    updated.slots⟩

theorem splice_preserves_presence :
    Accounting .pair bypassed 1 [1] ∧ view updated 10 = some 101 ∧
    view bypassed 10 = some 101 ∧ probe .pair both updated updated = none ∧
    probe .pair bypassed bypassed bypassed = some false := by
  have splice : Move .pair (.edit 10 (some 100) (some 101)) both updated :=
    .splice both.nodes.heap both.slots [sentinel] [twenty] ten replacement 10 101
      rfl rfl rfl rfl rfl rfl
  have snip : Move .pair .silent updated bypassed :=
    .snip updated.nodes.heap updated.slots [] [replacement, twenty] sentinel
      { ten with tag := .updated } rfl (by decide)
  exact ⟨.mutate (.mutate (delayed_insert .pair) splice) snip, rfl, rfl, rfl, rfl⟩

def reinserted : Snapshot :=
  let prev := afterHelp claimed.slots
  ⟨⟨insertHeap prev.nodes.heap sentinel replacement [twenty], [sentinel, replacement, twenty]⟩,
    put prev.slots 3 (some 101)⟩

/-- A reader retains the original allocation. By the time it sees the null
slot the same key is already live again, so only a historical witness works. -/
theorem delayed_miss_after_reinsert :
    Tracks .entry both 10 1 ∧
    Miss .entry both 1 [.edit 10 (some 100) none, .edit 10 none none, .silent,
      .edit 10 none (some 101)] reinserted ∧
    view both 10 = some 100 ∧ view reinserted 10 = some 101 := by
  have take : Move .entry (.edit 10 (some 100) none) both claimed :=
    .value both 1 10 (encode ten (some 2)) 100 none rfl rfl rfl rfl
  have mark : Move .entry (.edit 10 none none) claimed (deleted claimed.slots) :=
    .mark claimed.nodes.heap claimed.slots [sentinel] [twenty] ten 10 rfl rfl (fun _ => rfl)
  have snip : Move .entry .silent (deleted claimed.slots) (afterHelp claimed.slots) :=
    .snip (deleted claimed.slots).nodes.heap claimed.slots [] [twenty] sentinel
      { ten with tag := .deleted } rfl (by decide)
  have publish : Move .entry (.edit 10 none (some 101)) (afterHelp claimed.slots) reinserted :=
    .publish (afterHelp claimed.slots).nodes.heap claimed.slots [] [twenty] sentinel replacement
      10 101 rfl rfl rfl rfl (by decide) (by simp [rank, twenty, rankKey])
  refine ⟨.clean (next := some 2) rfl, .interfere take (.interfere mark
    (.interfere snip (.interfere publish ?_))), rfl, rfl⟩
  exact .stop (r := encode { ten with tag := .deleted } (some 2)) rfl (.inr ⟨rfl, rfl⟩)

end Starfish.SkipList.Map.Examples
