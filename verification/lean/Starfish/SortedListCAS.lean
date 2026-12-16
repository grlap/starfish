import Starfish.SortedList

/-!
# Heap and CAS model of the SortedList mutation protocol

Atomic words contain both a successor identity and the owner's mark. Keys and
addresses are distinct. Heap records persist after unlinking (a protected,
non-reusing allocation abstraction). Proofs below relate local successful CAS
steps to a ghost chain and its visible keys. Traversal/window validation and
Rust weak-memory/guard refinement are explicit remaining obligations.
-/

namespace Starfish.SortedList.CAS

inductive Tag where
  | live | deleted | updated
  deriving DecidableEq, Repr

structure Word where
  ptr : Option Nat
  tag : Tag := .live
  deriving DecidableEq, Repr

structure Record where
  key : Option Nat -- None is the head sentinel, not an ordinary key.
  next : Word
  deriving DecidableEq, Repr

abbrev Heap := Nat → Option Record

structure Cell where
  id : Nat
  key : Option Nat
  tag : Tag := .live
  deriving DecidableEq, Repr

def first (xs : List Cell) (tail : Option Nat := none) : Option Nat :=
  match xs with
  | [] => tail
  | x :: _ => some x.id

def encode (x : Cell) (next : Option Nat) : Record := ⟨x.key, ⟨next, x.tag⟩⟩

def write (h : Heap) (id : Nat) (r : Record) : Heap :=
  fun j => if j = id then some r else h j

/-- A finite, acyclic chain witness; uniqueness of identities is separate. -/
def Represents (h : Heap) : List Cell → Option Nat → Prop
  | [], _ => True
  | x :: xs, tail =>
    h x.id = some (encode x (first xs tail)) ∧ Represents h xs tail

instance representsDecidable (h : Heap) :
    (xs : List Cell) → (tail : Option Nat) → Decidable (Represents h xs tail)
  | [], _ => isTrue trivial
  | x :: xs, tail =>
    letI := representsDecidable h xs tail
    inferInstanceAs (Decidable
      (h x.id = some (encode x (first xs tail)) ∧ Represents h xs tail))

def visible : List Cell → List Nat
  | [] => []
  | x :: xs =>
    if x.tag = .live then
      match x.key with
      | none => visible xs
      | some key => key :: visible xs
    else visible xs

/-- A cached attempt can survive arbitrary intervening steps by other threads. -/
structure Attempt where
  thread : Nat
  address : Nat
  expected : Word
  desired : Word
  deriving Repr

inductive Outcome where
  | success
  | mismatch (actual : Word)
  | spurious
  | invalidAddress
  deriving DecidableEq, Repr

/-- SC CAS semantics. Spurious failure is modeled explicitly for weak CAS. -/
def execute (h : Heap) (a : Attempt) (spurious : Bool := false) : Heap × Outcome :=
  match h a.address with
  | none => (h, .invalidAddress)
  | some r =>
    if r.next = a.expected then
      if spurious then (h, .spurious)
      else (write h a.address { r with next := a.desired }, .success)
    else (h, .mismatch r.next)

theorem cas_success (h : Heap) (a : Attempt) (r : Record)
    (hr : h a.address = some r) (he : r.next = a.expected) :
    execute h a false = (write h a.address { r with next := a.desired }, .success) := by
  simp [execute, hr, he]

theorem cas_mismatch (h : Heap) (a : Attempt) (r : Record)
    (hr : h a.address = some r) (he : r.next ≠ a.expected) :
    execute h a false = (h, .mismatch r.next) := by
  simp [execute, hr, he]

theorem failed_cas_preserves_heap (h : Heap) (a : Attempt) (spurious : Bool)
    (hf : (execute h a spurious).2 ≠ .success) : (execute h a spurious).1 = h := by
  simp only [execute] at *
  split at * <;> simp_all
  split at * <;> simp_all
  split at * <;> simp_all

/-- Comparing the full word prevents publication through a frozen predecessor. -/
theorem frozen_predecessor_rejects_cas (h : Heap) (a : Attempt) (r : Record)
    (hr : h a.address = some r) (hm : r.next.tag ≠ .live)
    (he : a.expected.tag = .live) :
    execute h a false = (h, .mismatch r.next) := by
  apply cas_mismatch h a r hr
  intro eq
  exact hm (eq ▸ he)

theorem visible_append (a b : List Cell) : visible (a ++ b) = visible a ++ visible b := by
  induction a with
  | nil => rfl
  | cons x xs ih =>
    simp only [List.cons_append, visible]
    split
    · cases x.key <;> simp_all
    · exact ih

theorem first_append (a b : List Cell) (tail : Option Nat) :
    first (a ++ b) tail = first a (first b tail) := by
  cases a <;> rfl

theorem represents_append (h : Heap) (a b : List Cell) (tail : Option Nat) :
    Represents h (a ++ b) tail ↔
      Represents h a (first b tail) ∧ Represents h b tail := by
  induction a with
  | nil => simp [Represents]
  | cons x xs ih => simp [Represents, first_append, ih, and_assoc]

theorem represents_frame (h h' : Heap) (xs : List Cell) (tail : Option Nat)
    (hs : Represents h xs tail) (hf : ∀ x ∈ xs, h' x.id = h x.id) :
    Represents h' xs tail := by
  induction xs with
  | nil => trivial
  | cons x xs ih =>
    exact ⟨(hf x (by simp)).trans hs.1,
      ih hs.2 (fun y hy => hf y (by simp [hy]))⟩

theorem represents_write_away (h : Heap) (xs : List Cell) (tail : Option Nat)
    (hs : Represents h xs tail) (id : Nat) (r : Record)
    (ha : ∀ x ∈ xs, x.id ≠ id) : Represents (write h id r) xs tail := by
  apply represents_frame h _ xs tail hs
  intro x hx
  simp [write, ha x hx]

/-- Frame a local splice with unchanged first identity and untouched prefix cells. -/
theorem frame_splice (h h' : Heap) (before old new : List Cell) (tail : Option Nat)
    (hs : Represents h (before ++ old) tail)
    (hb : first old tail = first new tail)
    (hf : ∀ x ∈ before, h' x.id = h x.id)
    (hn : Represents h' new tail) : Represents h' (before ++ new) tail := by
  apply (represents_append h' before new tail).mpr
  constructor
  · rw [← hb]
    exact represents_frame h h' before _ ((represents_append h before old tail).mp hs).1 hf
  · exact hn

def insertHeap (h : Heap) (pred fresh : Cell) (after : List Cell) : Heap :=
  write (write h fresh.id (encode fresh (first after))) pred.id (encode pred (some fresh.id))

def markHeap (h : Heap) (victim : Cell) (after : List Cell) : Heap :=
  write h victim.id (encode { victim with tag := .deleted } (first after))

def unlinkHeap (h : Heap) (pred : Cell) (after : List Cell) : Heap :=
  write h pred.id (encode pred (first after))

def updateHeap (h : Heap) (victim fresh : Cell) (after : List Cell) : Heap :=
  write (write h fresh.id (encode fresh (first after))) victim.id
    (encode { victim with tag := .updated } (some fresh.id))

theorem insert_represents (h : Heap) (before after : List Cell) (pred fresh : Cell)
    (hs : Represents h (before ++ pred :: after) none)
    (hd : fresh.id ≠ pred.id)
    (hp : ∀ x ∈ before ++ after, x.id ≠ pred.id)
    (hn : ∀ x ∈ before ++ after, x.id ≠ fresh.id) :
    Represents (insertHeap h pred fresh after) (before ++ pred :: fresh :: after) none := by
  apply frame_splice h _ before (pred :: after) (pred :: fresh :: after) none hs rfl
  · intro x hx
    simp [insertHeap, write, hp x (by simp [hx]), hn x (by simp [hx])]
  · have ht := ((represents_append h before (pred :: after) none).mp hs).2.2
    refine ⟨?_, ?_, ?_⟩
    · simp [insertHeap, write, first]
    · simp [insertHeap, write, hd]
    · apply represents_frame h _ after none ht
      intro x hx
      simp [insertHeap, write, hp x (by simp [hx]), hn x (by simp [hx])]

theorem mark_represents (h : Heap) (before after : List Cell) (victim : Cell)
    (hs : Represents h (before ++ victim :: after) none)
    (ha : ∀ x ∈ before ++ after, x.id ≠ victim.id) :
    Represents (markHeap h victim after)
      (before ++ { victim with tag := .deleted } :: after) none := by
  apply frame_splice h _ before (victim :: after)
    ({ victim with tag := .deleted } :: after) none hs rfl
  · intro x hx
    simp [markHeap, write, ha x (by simp [hx])]
  · constructor
    · simp [markHeap, write]
    · exact represents_write_away h after none
        ((represents_append h before (victim :: after) none).mp hs).2.2
        victim.id _ (fun x hx => ha x (by simp [hx]))

theorem unlink_represents (h : Heap) (before after : List Cell) (pred victim : Cell)
    (hs : Represents h (before ++ pred :: victim :: after) none)
    (ha : ∀ x ∈ before ++ after, x.id ≠ pred.id) :
    Represents (unlinkHeap h pred after) (before ++ pred :: after) none := by
  apply frame_splice h _ before (pred :: victim :: after) (pred :: after) none hs rfl
  · intro x hx
    simp [unlinkHeap, write, ha x (by simp [hx])]
  · constructor
    · simp [unlinkHeap, write]
    · exact represents_write_away h after none
        ((represents_append h before (pred :: victim :: after) none).mp hs).2.2.2
        pred.id _ (fun x hx => ha x (by simp [hx]))

theorem update_represents (h : Heap) (before after : List Cell) (victim fresh : Cell)
    (hs : Represents h (before ++ victim :: after) none)
    (hd : fresh.id ≠ victim.id)
    (hp : ∀ x ∈ before ++ after, x.id ≠ victim.id)
    (hn : ∀ x ∈ before ++ after, x.id ≠ fresh.id) :
    Represents (updateHeap h victim fresh after)
      (before ++ { victim with tag := .updated } :: fresh :: after) none := by
  apply frame_splice h _ before (victim :: after)
    ({ victim with tag := .updated } :: fresh :: after) none hs rfl
  · intro x hx
    simp [updateHeap, write, hp x (by simp [hx]), hn x (by simp [hx])]
  · refine ⟨?_, ?_, ?_⟩
    · simp [updateHeap, write, first]
    · simp [updateHeap, write, hd]
    · apply represents_frame h _ after none
        ((represents_append h before (victim :: after) none).mp hs).2.2
      intro x hx
      simp [updateHeap, write, hp x (by simp [hx]), hn x (by simp [hx])]

/-! The heap rewrites above are exactly successful atomic-word replacements,
after private initialization of an allocated fresh node where applicable. -/

theorem insert_is_cas (h : Heap) (before after : List Cell) (pred fresh : Cell)
    (thread : Nat) (hs : Represents h (before ++ pred :: after) none)
    (hp : pred.tag = .live) (hd : fresh.id ≠ pred.id) :
    execute (write h fresh.id (encode fresh (first after)))
      ⟨thread, pred.id, ⟨first after, .live⟩, ⟨some fresh.id, .live⟩⟩ false =
      (insertHeap h pred fresh after, .success) := by
  have hr := ((represents_append h before (pred :: after) none).mp hs).2.1
  simp [execute, write, Ne.symm hd, hr, encode, hp, insertHeap]

theorem mark_is_cas (h : Heap) (before after : List Cell) (victim : Cell)
    (thread : Nat) (hs : Represents h (before ++ victim :: after) none)
    (hp : victim.tag = .live) :
    execute h ⟨thread, victim.id, ⟨first after, .live⟩, ⟨first after, .deleted⟩⟩ false =
      (markHeap h victim after, .success) := by
  have hr := ((represents_append h before (victim :: after) none).mp hs).2.1
  simp [execute, hr, encode, hp, markHeap]

theorem unlink_is_cas (h : Heap) (before after : List Cell) (pred victim : Cell)
    (thread : Nat) (hs : Represents h (before ++ pred :: victim :: after) none)
    (hp : pred.tag = .live) :
    execute h ⟨thread, pred.id, ⟨some victim.id, .live⟩, ⟨first after, .live⟩⟩ false =
      (unlinkHeap h pred after, .success) := by
  have hr := ((represents_append h before (pred :: victim :: after) none).mp hs).2.1
  simp [execute, hr, encode, first, hp, unlinkHeap]

theorem update_is_cas (h : Heap) (before after : List Cell) (victim fresh : Cell)
    (thread : Nat) (hs : Represents h (before ++ victim :: after) none)
    (hp : victim.tag = .live) (hd : fresh.id ≠ victim.id) :
    execute (write h fresh.id (encode fresh (first after)))
      ⟨thread, victim.id, ⟨first after, .live⟩, ⟨some fresh.id, .updated⟩⟩ false =
      (updateHeap h victim fresh after, .success) := by
  have hr := ((represents_append h before (victim :: after) none).mp hs).2.1
  simp [execute, write, Ne.symm hd, hr, encode, hp, updateHeap]

theorem insert_boundary (before after : List Nat) (key : Nat)
    (hb : ∀ k ∈ before, k < key) (ha : ∀ k ∈ after, key < k) :
    insert key (before ++ after) = before ++ key :: after := by
  induction before with
  | nil =>
    cases after with
    | nil => rfl
    | cons k ks => simp [insert, ha k (by simp)]
  | cons k ks ih =>
    have hk := hb k (by simp)
    have hn : ¬key < k := by omega
    have he : key ≠ k := by omega
    simp [insert, hn, he, ih (fun k hm => hb k (by simp [hm]))]

theorem erase_append (key : Nat) (before after : List Nat) :
    erase key (before ++ after) = erase key before ++ erase key after := by
  induction before with
  | nil => rfl
  | cons k ks ih => simp only [List.cons_append, erase]; split <;> simp_all

theorem nodup_focus (before after : List Nat) (id : Nat)
    (hs : (before ++ id :: after).Nodup) : id ∉ before ∧ id ∉ after := by
  have h := List.nodup_append.mp hs
  refine ⟨?_, (List.nodup_cons.mp h.2.1).1⟩
  intro hi
  exact h.2.2 id hi id (by simp) rfl

theorem insert_visible (before after : List Cell) (pred fresh : Cell) (key : Nat)
    (hf : fresh.tag = .live) (hk : fresh.key = some key)
    (hb : ∀ k ∈ visible (before ++ [pred]), k < key)
    (ha : ∀ k ∈ visible after, key < k) :
    visible (before ++ pred :: fresh :: after) =
      insert key (visible (before ++ pred :: after)) := by
  have h1 : before ++ pred :: after = (before ++ [pred]) ++ after := by simp
  have h2 : before ++ pred :: fresh :: after = (before ++ [pred]) ++ fresh :: after := by simp
  rw [h1, h2, visible_append (before ++ [pred]) after,
    visible_append (before ++ [pred]) (fresh :: after), insert_boundary _ _ key hb ha]
  simp [visible, hf, hk]

theorem mark_visible (before after : List Cell) (victim : Cell) (key : Nat)
    (hv : victim.tag = .live) (hk : victim.key = some key)
    (hs : Ordered (visible (before ++ victim :: after))) :
    visible (before ++ { victim with tag := .deleted } :: after) =
      erase key (visible (before ++ victim :: after)) := by
  have ho : Ordered (visible before ++ key :: visible after) := by
    simpa [visible_append, visible, hv, hk] using hs
  have hn := nodup_focus (visible before) (visible after) key (ordered_nodup _ ho)
  simp [visible_append, visible, hv, hk, erase_append, erase,
    erase_absent key _ hn.1, erase_absent key _ hn.2]

theorem unlink_visible (before after : List Cell) (pred victim : Cell)
    (hm : victim.tag ≠ .live) :
    visible (before ++ pred :: after) = visible (before ++ pred :: victim :: after) := by
  simp only [visible_append, visible]
  split <;> simp_all

theorem update_visible (before after : List Cell) (victim fresh : Cell) (key : Nat)
    (hv : victim.tag = .live) (hk : victim.key = some key)
    (hf : fresh.tag = .live) (hfk : fresh.key = some key) :
    visible (before ++ { victim with tag := .updated } :: fresh :: after) =
      visible (before ++ victim :: after) := by
  simp [visible_append, visible, hv, hk, hf, hfk]

theorem represents_unique (h : Heap) (xs ys : List Cell)
    (hx : Represents h xs none) (hy : Represents h ys none)
    (hp : first xs = first ys) : xs = ys := by
  induction xs generalizing ys with
  | nil => cases ys <;> simp_all [first]
  | cons x xs ih =>
    cases ys with
    | nil => simp [first] at hp
    | cons y ys =>
      have hid : x.id = y.id := Option.some.inj hp
      have hr : encode x (first xs) = encode y (first ys) :=
        Option.some.inj (hx.1.symm.trans ((congrArg h hid).trans hy.1))
      have hnext := congrArg (fun r : Record => r.next.ptr) hr
      have htail := ih ys hx.2 hy.2 hnext
      have hkey := congrArg Record.key hr
      have htag := congrArg (fun r : Record => r.next.tag) hr
      have hc : x = y := by
        cases x; cases y
        simp_all [encode]
      simp [hc, htail]

/-- A finite chain ending at null in a functional heap cannot revisit an address. -/
theorem represents_nodup (h : Heap) (xs : List Cell) (hs : Represents h xs none) :
    (xs.map Cell.id).Nodup := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    apply List.nodup_cons.mpr
    refine ⟨?_, ih hs.2⟩
    intro hm
    obtain ⟨y, hy, hid⟩ := List.mem_map.mp hm
    obtain ⟨before, after, rfl⟩ := List.append_of_mem hy
    have ht := (represents_append h before (y :: after) none).mp hs.2
    have he := represents_unique h (x :: (before ++ y :: after)) (y :: after)
      hs ht.2 (by simp [first, hid])
    have hl := congrArg List.length he
    simp at hl
    omega

theorem represents_fresh (h : Heap) (xs : List Cell) (hs : Represents h xs none)
    (id : Nat) (hf : h id = none) : ∀ x ∈ xs, x.id ≠ id := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    intro y hy
    rcases List.mem_cons.mp hy with rfl | hy
    · intro hid
      have hr := hs.1
      rw [hid, hf] at hr
      contradiction
    · exact ih hs.2 y hy

theorem represents_focus (h : Heap) (before after : List Cell) (x : Cell)
    (hs : Represents h (before ++ x :: after) none) :
    ∀ y ∈ before ++ after, y.id ≠ x.id := by
  have hn := represents_nodup h _ hs
  simp only [List.map_append, List.map_cons] at hn
  have hf := nodup_focus (before.map Cell.id) (after.map Cell.id) x.id hn
  intro y hy he
  rcases List.mem_append.mp hy with hy | hy
  · exact hf.1 (List.mem_map.mpr ⟨y, hy, he⟩)
  · exact hf.2 (List.mem_map.mpr ⟨y, hy, he⟩)

structure State where
  heap : Heap
  chain : List Cell -- ghost witness, not information available to Rust threads

def Invariant (s : State) : Prop :=
  Represents s.heap s.chain none ∧ Ordered (visible s.chain)

inductive Event where
  | insert (key : Nat)
  | erase (key : Nat)
  | silent
  deriving DecidableEq, Repr

def abstractStep (event : Event) (keys : List Nat) : List Nat :=
  match event with
  | .insert key => insert key keys
  | .erase key => erase key keys
  | .silent => keys

/-!
`Step` specifies admissible mutation windows. The insertion inequalities are
preconditions on the current window, not conclusions assumed about the result.
Deriving these preconditions from Rust traversal and stale thread observations
is a separate refinement obligation. There are no post-state invariant premises.
Fresh initialization is private and grouped with publication; addresses are not
reused. Thread identities permit arbitrary interleavings of enabled steps.
-/
inductive Step : Nat → Event → State → State → Prop where
  | insert (h : Heap) (before after : List Cell) (pred fresh : Cell) (key thread : Nat)
      (allocatedFresh : h fresh.id = none)
      (predLive : pred.tag = .live) (freshLive : fresh.tag = .live)
      (freshKey : fresh.key = some key)
      (below : ∀ k ∈ visible (before ++ [pred]), k < key)
      (above : ∀ k ∈ visible after, key < k) :
      Step thread (.insert key) ⟨h, before ++ pred :: after⟩
        ⟨insertHeap h pred fresh after, before ++ pred :: fresh :: after⟩
  | mark (h : Heap) (before after : List Cell) (victim : Cell) (key thread : Nat)
      (victimLive : victim.tag = .live) (victimKey : victim.key = some key) :
      Step thread (.erase key) ⟨h, before ++ victim :: after⟩
        ⟨markHeap h victim after, before ++ { victim with tag := .deleted } :: after⟩
  | unlink (h : Heap) (before after : List Cell) (pred victim : Cell) (thread : Nat)
      (predLive : pred.tag = .live) (victimMarked : victim.tag ≠ .live) :
      Step thread .silent ⟨h, before ++ pred :: victim :: after⟩
        ⟨unlinkHeap h pred after, before ++ pred :: after⟩
  | update (h : Heap) (before after : List Cell) (victim fresh : Cell) (key thread : Nat)
      (allocatedFresh : h fresh.id = none)
      (victimLive : victim.tag = .live) (victimKey : victim.key = some key)
      (freshLive : fresh.tag = .live) (freshKey : fresh.key = some key) :
      Step thread .silent ⟨h, before ++ victim :: after⟩
        ⟨updateHeap h victim fresh after,
          before ++ { victim with tag := .updated } :: fresh :: after⟩
  | failed (h : Heap) (chain : List Cell) (a : Attempt) (spurious : Bool)
      (allocated : ∃ r, h a.address = some r)
      (failure : (execute h a spurious).2 ≠ .success) :
      Step a.thread .silent ⟨h, chain⟩ ⟨(execute h a spurious).1, chain⟩

theorem step_represents {thread : Nat} {event : Event} {s s' : State}
    (step : Step thread event s s') (hs : Represents s.heap s.chain none) :
    Represents s'.heap s'.chain none := by
  cases step with
  | insert h before after pred fresh key thread hf hp hfl hfk hb ha =>
    have hn := represents_fresh h _ hs fresh.id hf
    exact insert_represents h before after pred fresh hs
      (Ne.symm (hn pred (by simp))) (represents_focus h before after pred hs)
      (fun x hx => hn x (by simp only [List.mem_append, List.mem_cons] at *; grind))
  | mark h before after victim key thread hv hk =>
    exact mark_represents h before after victim hs (represents_focus h before after victim hs)
  | unlink h before after pred victim thread hp hm =>
    apply unlink_represents h before after pred victim hs
    have hf := represents_focus h before (victim :: after) pred hs
    intro x hx
    apply hf x
    simp only [List.mem_append, List.mem_cons] at *
    grind
  | update h before after victim fresh key thread hf hv hk hfl hfk =>
    have hn := represents_fresh h _ hs fresh.id hf
    exact update_represents h before after victim fresh hs
      (Ne.symm (hn victim (by simp))) (represents_focus h before after victim hs)
      (fun x hx => hn x (by simp only [List.mem_append, List.mem_cons] at *; grind))
  | failed h chain a spurious allocated hf =>
    simpa only [failed_cas_preserves_heap h a spurious hf] using hs

theorem step_refines {thread : Nat} {event : Event} {s s' : State}
    (step : Step thread event s s') (hs : Ordered (visible s.chain)) :
    visible s'.chain = abstractStep event (visible s.chain) := by
  cases step with
  | insert h before after pred fresh key thread hf hp hfl hfk hb ha =>
    exact insert_visible before after pred fresh key hfl hfk hb ha
  | mark h before after victim key thread hv hk =>
    exact mark_visible before after victim key hv hk hs
  | unlink h before after pred victim thread hp hm =>
    exact unlink_visible before after pred victim hm
  | update h before after victim fresh key thread hf hv hk hfl hfk =>
    exact update_visible before after victim fresh key hv hk hfl hfk
  | failed => rfl

theorem step_invariant {thread : Nat} {event : Event} {s s' : State}
    (step : Step thread event s s') (hs : Invariant s) : Invariant s' := by
  refine ⟨step_represents step hs.1, ?_⟩
  rw [step_refines step hs.2]
  cases event with
  | insert key => exact ordered_insert key _ hs.2
  | erase key => exact ordered_erase key _ hs.2
  | silent => exact hs.2

inductive Execution : List Event → State → State → Prop where
  | done (s : State) : Execution [] s s
  | next {thread : Nat} {event : Event} {events : List Event} {s mid last : State}
      (step : Step thread event s mid) (rest : Execution events mid last) :
      Execution (event :: events) s last

def abstractRun : List Event → List Nat → List Nat
  | [], keys => keys
  | e :: es, keys => abstractRun es (abstractStep e keys)

/-- Unbounded finite mutation traces simulate the sequential ordered-set model. -/
theorem execution_refines {events : List Event} {s last : State}
    (execution : Execution events s last) (hs : Invariant s) :
    Invariant last ∧ visible last.chain = abstractRun events (visible s.chain) := by
  induction execution with
  | done => exact ⟨hs, rfl⟩
  | next step rest ih =>
    obtain ⟨hinv, hsim⟩ := ih (step_invariant step hs)
    exact ⟨hinv, by simpa only [abstractRun, step_refines step hs.2] using hsim⟩

/-! Heap reachability follows stored successor identities, including marked nodes. -/
inductive Reachable (h : Heap) : Option Nat → Nat → Prop where
  | here (id : Nat) : Reachable h (some id) id
  | next {id target : Nat} {r : Record}
      (record : h id = some r) (rest : Reachable h r.next.ptr target) :
      Reachable h (some id) target

theorem reachable_iff_mem (h : Heap) (xs : List Cell) (target : Nat)
    (hs : Represents h xs none) :
    Reachable h (first xs) target ↔ target ∈ xs.map Cell.id := by
  induction xs with
  | nil =>
    constructor
    · intro hr; cases hr
    · simp
  | cons x xs ih =>
    constructor
    · intro hr
      cases hr with
      | here => simp
      | next record rest =>
        have he := Option.some.inj (record.symm.trans hs.1)
        subst he
        exact List.mem_cons.mpr (Or.inr ((ih hs.2).mp rest))
    · intro hm
      rcases List.mem_cons.mp hm with he | hm
      · subst target
        exact .here x.id
      · exact .next hs.1 ((ih hs.2).mpr hm)

/-- A successful snip removes the victim from root reachability, not just visibility. -/
theorem unlinked_unreachable (h : Heap) (before after : List Cell) (pred victim : Cell)
    (hs : Represents h (before ++ pred :: victim :: after) none) :
    ¬Reachable (unlinkHeap h pred after) (first (before ++ pred :: after)) victim.id := by
  have hp := represents_focus h before (victim :: after) pred hs
  have hp' : ∀ x ∈ before ++ after, x.id ≠ pred.id := by
    intro x hx
    apply hp x
    simp only [List.mem_append, List.mem_cons] at *
    grind
  have hnew := unlink_represents h before after pred victim hs hp'
  rw [reachable_iff_mem _ _ victim.id hnew]
  intro hm
  obtain ⟨x, hx, he⟩ := List.mem_map.mp hm
  have hf := represents_focus h (before ++ [pred]) after victim (by simpa using hs)
  exact hf x (by simpa using hx) he

/-- Unlinking does not free memory: guard-protected stale references still have a record. -/
theorem unlink_keeps_victim_record (h : Heap) (before after : List Cell) (pred victim : Cell)
    (hs : Represents h (before ++ pred :: victim :: after) none) :
    unlinkHeap h pred after victim.id = h victim.id := by
  have hn := represents_focus h before (victim :: after) pred hs
  simp [unlinkHeap, write, hn victim (by simp)]

def HasSentinel : List Cell → Prop
  | [] => False
  | x :: _ => x.id = 0 ∧ x.key = none ∧ x.tag = .live

theorem step_sentinel {thread : Nat} {event : Event} {s s' : State}
    (step : Step thread event s s') (hs : HasSentinel s.chain) : HasSentinel s'.chain := by
  cases step with
  | insert h before after pred fresh key thread hf hp hfl hfk hb ha =>
    cases before <;> simpa [HasSentinel] using hs
  | mark h before after victim key thread hv hk =>
    cases before with
    | nil => simp_all [HasSentinel]
    | cons x xs => simpa [HasSentinel] using hs
  | unlink h before after pred victim thread hp hm =>
    cases before <;> simpa [HasSentinel] using hs
  | update h before after victim fresh key thread hf hv hk hfl hfk =>
    cases before with
    | nil => simp_all [HasSentinel]
    | cons x xs => simpa [HasSentinel] using hs
  | failed => exact hs

theorem execution_sentinel {events : List Event} {s last : State}
    (execution : Execution events s last) (hs : HasSentinel s.chain) : HasSentinel last.chain := by
  induction execution with
  | done => exact hs
  | next step rest ih => exact ih (step_sentinel step hs)

def sentinel : Cell := ⟨0, none, .live⟩

def initial : State := ⟨write (fun _ => none) 0 (encode sentinel none), [sentinel]⟩

theorem initial_invariant : Invariant initial := by
  simp [Invariant, initial, Represents, write, first, sentinel, visible, Ordered]

theorem initial_sentinel : HasSentinel initial.chain := by
  simp [initial, HasSentinel, sentinel]

theorem execution_from_empty {events : List Event} {last : State}
    (execution : Execution events initial last) :
    Invariant last ∧ HasSentinel last.chain ∧ (last.chain.map Cell.id).Nodup ∧
      (visible last.chain).Nodup ∧ visible last.chain = abstractRun events [] := by
  have hr := execution_refines execution initial_invariant
  exact ⟨hr.1, execution_sentinel execution initial_sentinel,
    represents_nodup last.heap last.chain hr.1.1, ordered_nodup _ hr.1.2,
    by simpa [initial, visible, sentinel] using hr.2⟩

end Starfish.SortedList.CAS
