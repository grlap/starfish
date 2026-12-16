import Std

/-!
# SortedList specification

An ordered-set specification for `starfish-core`'s Harris-style sorted list,
specialized to natural-number keys. The physical view retains logically deleted
nodes. Marking removes keys from the abstract view; unlinking marked nodes is
abstractly invisible. This is not a translation or verification of Rust atomics,
addresses, allocation, guards, map values, or operation histories.
-/

namespace Starfish.SortedList

/-- Strict order implies both ascending traversal and absence of duplicate keys. -/
def Ordered : List Nat → Prop
  | [] => True
  | x :: xs => (∀ y ∈ xs, x < y) ∧ Ordered xs

/-- Duplicate insertion is a no-op, matching the sorted collection's set semantics. -/
def insert (key : Nat) : List Nat → List Nat
  | [] => [key]
  | x :: xs =>
    if key < x then key :: x :: xs
    else if key = x then x :: xs
    else x :: insert key xs

/-- Remove a key. On ordered input there is at most one matching element. -/
def erase (key : Nat) : List Nat → List Nat
  | [] => []
  | x :: xs => if key = x then erase key xs else x :: erase key xs

theorem mem_insert (key y : Nat) (xs : List Nat) :
    y ∈ insert key xs ↔ y = key ∨ y ∈ xs := by
  induction xs with
  | nil => simp [insert]
  | cons x xs ih =>
    simp only [insert]
    split
    · simp only [List.mem_cons]
    · split
      · rename_i h
        subst key
        simp only [List.mem_cons]
        grind
      · simp only [List.mem_cons, ih]
        grind

theorem mem_erase (key y : Nat) (xs : List Nat) :
    y ∈ erase key xs ↔ y ∈ xs ∧ y ≠ key := by
  induction xs with
  | nil => simp [erase]
  | cons x xs ih =>
    simp only [erase]
    split
    · rename_i h
      subst key
      simp only [ih, List.mem_cons]
      grind
    · rename_i h
      simp only [List.mem_cons, ih]
      constructor
      · intro hy
        rcases hy with rfl | ⟨hy, hn⟩
        · exact ⟨Or.inl rfl, Ne.symm h⟩
        · exact ⟨Or.inr hy, hn⟩
      · rintro ⟨rfl | hy, hn⟩
        · exact Or.inl rfl
        · exact Or.inr ⟨hy, hn⟩

theorem ordered_insert (key : Nat) (xs : List Nat) (hs : Ordered xs) :
    Ordered (insert key xs) := by
  induction xs with
  | nil => simp [insert, Ordered]
  | cons x xs ih =>
    obtain ⟨hhead, htail⟩ := hs
    simp only [insert]
    split
    · rename_i hlt
      refine ⟨?_, hhead, htail⟩
      intro y hy
      rcases List.mem_cons.mp hy with rfl | hy
      · exact hlt
      · exact Nat.lt_trans hlt (hhead y hy)
    · rename_i hnlt
      split
      · exact ⟨hhead, htail⟩
      · rename_i hne
        refine ⟨?_, ih htail⟩
        intro y hy
        rcases (mem_insert key y xs).mp hy with rfl | hy
        · omega
        · exact hhead y hy

theorem ordered_erase (key : Nat) (xs : List Nat) (hs : Ordered xs) :
    Ordered (erase key xs) := by
  induction xs with
  | nil => trivial
  | cons x xs ih =>
    obtain ⟨hhead, htail⟩ := hs
    simp only [erase]
    split
    · exact ih htail
    · exact ⟨fun y hy => hhead y ((mem_erase key y xs).mp hy).1, ih htail⟩

theorem ordered_nodup (xs : List Nat) (hs : Ordered xs) : xs.Nodup := by
  induction xs with
  | nil => exact List.nodup_nil
  | cons x xs ih =>
    obtain ⟨hhead, htail⟩ := hs
    apply List.nodup_cons.mpr
    exact ⟨fun hx => Nat.lt_irrefl x (hhead x hx), ih htail⟩

theorem insert_existing (key : Nat) (xs : List Nat) (hs : Ordered xs)
    (hm : key ∈ xs) : insert key xs = xs := by
  induction xs with
  | nil => simp at hm
  | cons x xs ih =>
    obtain ⟨hhead, htail⟩ := hs
    rcases List.mem_cons.mp hm with rfl | hm
    · simp [insert]
    · have hx := hhead key hm
      have hnlt : ¬key < x := by omega
      have hne : key ≠ x := by omega
      simp [insert, hnlt, hne, ih htail hm]

theorem insert_idempotent (key : Nat) (xs : List Nat) (hs : Ordered xs) :
    insert key (insert key xs) = insert key xs :=
  insert_existing key _ (ordered_insert key xs hs) ((mem_insert key key xs).mpr (Or.inl rfl))

theorem erase_absent (key : Nat) (xs : List Nat) (hm : key ∉ xs) :
    erase key xs = xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    have hn : key ≠ x := fun h => hm (List.mem_cons.mpr (Or.inl h))
    have ht : key ∉ xs := fun h => hm (List.mem_cons.mpr (Or.inr h))
    simp [erase, hn, ih ht]

theorem erase_idempotent (key : Nat) (xs : List Nat) :
    erase key (erase key xs) = erase key xs := by
  apply erase_absent
  intro hm
  exact ((mem_erase key key xs).mp hm).2 rfl

/-- A list carrying its invariant: every exported constructor preserves it. -/
structure VerifiedList where
  keys : List Nat
  ordered : Ordered keys

def VerifiedList.empty : VerifiedList := ⟨[], trivial⟩

def VerifiedList.insert (s : VerifiedList) (key : Nat) : VerifiedList :=
  ⟨Starfish.SortedList.insert key s.keys, ordered_insert key s.keys s.ordered⟩

def VerifiedList.erase (s : VerifiedList) (key : Nat) : VerifiedList :=
  ⟨Starfish.SortedList.erase key s.keys, ordered_erase key s.keys s.ordered⟩

inductive Action where
  | insert (key : Nat)
  | erase (key : Nat)
  deriving Repr

def run : List Action → VerifiedList → VerifiedList
  | [], s => s
  | .insert k :: rest, s => run rest (s.insert k)
  | .erase k :: rest, s => run rest (s.erase k)

/-- Any finite sequential history preserves strict ordering and uniqueness. -/
theorem run_invariant (ops : List Action) (s : VerifiedList) :
    Ordered (run ops s).keys ∧ (run ops s).keys.Nodup :=
  ⟨(run ops s).ordered, ordered_nodup _ (run ops s).ordered⟩

/-- The Rust mark bit belongs to this node, although stored in its next pointer. -/
structure Node where
  key : Nat
  marked : Bool := false
  deriving DecidableEq, Repr

/-- Abstraction of the reachable chain: only unmarked keys are visible. -/
def live : List Node → List Nat
  | [] => []
  | n :: ns => if n.marked then live ns else n.key :: live ns

/-- Logical deletion, expressed over a chain without pointer identity. -/
def mark (key : Nat) : List Node → List Node
  | [] => []
  | n :: ns =>
    (if n.key = key then { n with marked := true } else n) :: mark key ns

/-- Physical cleanup removes only nodes already logically deleted. -/
def sweep : List Node → List Node
  | [] => []
  | n :: ns => if n.marked then sweep ns else n :: sweep ns

theorem live_append (a b : List Node) : live (a ++ b) = live a ++ live b := by
  induction a with
  | nil => rfl
  | cons n ns ih => simp only [List.cons_append, live]; split <;> simp_all

/-- Removing a marked node anywhere in the chain has no abstract effect. -/
theorem unlink_marked (before after : List Node) (key : Nat) :
    live (before ++ { key := key, marked := true } :: after) =
      live (before ++ after) := by
  simp [live_append, live]

theorem live_sweep (ns : List Node) : live (sweep ns) = live ns := by
  induction ns with
  | nil => rfl
  | cons n ns ih =>
    cases n with
    | mk key marked => cases marked <;> simp_all [sweep, live]

/-- Marking is deletion at the abstract level, before physical unlinking. -/
theorem live_mark (key : Nat) (ns : List Node) :
    live (mark key ns) = erase key (live ns) := by
  induction ns with
  | nil => rfl
  | cons n ns ih =>
    cases n with
    | mk k marked =>
      cases marked <;> by_cases hk : k = key <;> simp_all [mark, live, erase, eq_comm]

theorem mark_preserves_order (key : Nat) (ns : List Node) (hs : Ordered (live ns)) :
    Ordered (live (mark key ns)) := by
  rw [live_mark]
  exact ordered_erase key (live ns) hs

theorem sweep_preserves_order (ns : List Node) (hs : Ordered (live ns)) :
    Ordered (live (sweep ns)) := by
  simpa only [live_sweep] using hs

/-- Two-phase deletion has exactly the membership effect of abstract erase. -/
theorem two_phase_delete (key y : Nat) (ns : List Node) :
    y ∈ live (sweep (mark key ns)) ↔ y ∈ live ns ∧ y ≠ key := by
  rw [live_sweep, live_mark, mem_erase]

/-- Cleanup is idempotent, including at the physical-chain level. -/
theorem sweep_idempotent (ns : List Node) : sweep (sweep ns) = sweep ns := by
  induction ns with
  | nil => rfl
  | cons n ns ih =>
    cases n with
    | mk key marked => cases marked <;> simp_all [sweep]

-- Executable boundary examples, also checked by the kernel.
example : (run [.insert 3, .insert 1, .insert 3, .insert 2, .erase 3]
    VerifiedList.empty).keys = [1, 2] := by decide

example : live (mark 2 [⟨1, false⟩, ⟨2, false⟩, ⟨3, false⟩]) = [1, 3] := by decide

example : sweep [⟨1, false⟩, ⟨2, true⟩, ⟨3, false⟩] = [⟨1, false⟩, ⟨3, false⟩] := by decide

end Starfish.SortedList
