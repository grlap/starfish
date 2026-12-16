import Starfish.SortedListTraversal

/-!
# SkipList map operations at level zero

Lift the existing heap/CAS steps to values indexed by allocation identity.
The two kinds of update differ: Pair replaces a carrier, MapEntry modifies a
slot. A claimed slot stays null even while the node is structurally live.
All identities are retained. Each move describes an admitted atomic mutation,
not the search program that found its window.
-/

namespace Starfish.SkipList.Map

open Starfish.SortedList Starfish.SortedList.CAS

abbrev Table := Nat → Option Nat

structure Snapshot where
  nodes : State
  slots : Table

def put (t : Table) (i : Nat) (v : Option Nat) : Table :=
  fun j => if j = i then v else t j

/-- The sentinel and structurally marked cells never carry a binding. -/
def lookup (slots : Table) : List Cell → Table
  | [] => fun _ => none
  | c :: cs => fun k =>
    if c.tag = .live ∧ c.key = some k then slots c.id else lookup slots cs k

def view (s : Snapshot) := lookup s.slots s.nodes.chain

theorem lookup_absent {vs : Table} {xs : List Cell} {k : Nat}
    (missing : k ∉ visible xs) : lookup vs xs k = none := by
  induction xs with
  | nil => rfl
  | cons c cs ih =>
    have tail : k ∉ visible cs := by
      intro h
      apply missing
      cases hk : c.key <;> simp [visible, hk, h] <;> split <;> simp_all
    have no : ¬ (c.tag = .live ∧ c.key = some k) := by
      rintro ⟨hl, hk⟩
      simp [visible, hl, hk] at missing
    simp only [lookup, if_neg no, ih tail]

theorem lookup_append (vs : Table) (xs ys : List Cell) (k : Nat) :
    lookup vs (xs ++ ys) k =
      if k ∈ visible xs then lookup vs xs k else lookup vs ys k := by
  induction xs with
  | nil => simp [visible]
  | cons c cs ih =>
    by_cases live : c.tag = .live
    · cases hk : c.key with
      | none => simp [lookup, visible, live, hk, ih]
      | some key =>
        by_cases eq : key = k
        · simp [lookup, visible, live, hk, eq]
        · simp [lookup, visible, live, hk, eq, Ne.symm eq, ih]
    · simp [lookup, visible, live, ih]

theorem lookup_frame (vs : Table) (xs : List Cell) (id : Nat) (new : Option Nat)
    (other : ∀ c ∈ xs, c.id ≠ id) :
    lookup (put vs id new) xs = lookup vs xs := by
  induction xs with
  | nil => rfl
  | cons c cs ih =>
    have h := other c (by simp)
    have tail := ih (fun x hx => other x (by simp [hx]))
    funext k
    simp only [lookup, tail]
    simp [put, h]

/-- A particular live carrier is the only structural match for its key. -/
theorem focus_bounds {xs ys : List Cell} {c : Cell} {k : Nat}
    (ordered : Ordered (visible (xs ++ c :: ys)))
    (live : c.tag = .live) (key : c.key = some k) :
    k ∉ visible xs ∧ k ∉ visible ys := by
  simp only [visible_append, visible, live, key, if_true] at ordered
  exact nodup_focus _ _ _ (ordered_nodup _ ordered)

theorem lookup_live {s : Snapshot} {id r k}
    (inv : Invariant s.nodes) (complete : LiveComplete s.nodes)
    (record : s.nodes.heap id = some r) (live : r.next.tag = .live)
    (key : r.key = some k) : view s k = s.slots id := by
  obtain ⟨xs, c, ys, chain, cid, cl, ck, _⟩ :=
    matching_window s.nodes id r.next r inv.1 complete record rfl live
  have bounds := focus_bounds (chain ▸ inv.2) cl (ck.trans key)
  simp [view, chain, lookup_append, bounds.1, lookup, cl, ck, key, cid]

inductive Backend where
  | pair
  | entry
  deriving DecidableEq

/-- Pair has no tombstone. An unclaimed MapEntry cannot be structurally marked. -/
structure Valid (b : Backend) (s : Snapshot) : Prop where
  inv : Invariant s.nodes
  sorted : PhysicalOrder s.nodes.chain
  complete : LiveComplete s.nodes
  head : HasSentinel s.nodes.chain
  ordinary : ∀ id r, s.nodes.heap id = some r → id ≠ 0 → r.key ≠ none
  pair : b = .pair → ∀ id r, s.nodes.heap id = some r → r.key ≠ none →
    s.slots id ≠ none
  entry : b = .entry → ∀ id r, s.nodes.heap id = some r → s.slots id ≠ none →
    r.next.tag = .live

def empty : Snapshot := ⟨initial, fun _ => none⟩

theorem empty_valid (b) : Valid b empty := by
  refine ⟨initial_invariant, by simp [empty, initial, PhysicalOrder], initial_liveComplete,
    initial_sentinel, ?_, ?_, ?_⟩
  · simp [empty, initial, write]
  · intro _ id r h
    simp [empty, initial, write] at h
    obtain ⟨_, rfl⟩ := h
    simp [encode, sentinel]
  · simp [empty]

/-- Each edit records both the overwritten value and the new value.
A null-to-null edit is physical cleanup after a claim. -/
inductive Change where
  | edit (key : Nat) (old new : Option Nat)
  | silent

def Applies : Change → Table → Table → Prop
  | .edit k old new, m, n => m k = old ∧ n = put m k new
  | .silent, m, n => n = m

inductive Move (b : Backend) : Change → Snapshot → Snapshot → Prop where
  | publish (h : Heap) (vs : Table) (xs ys : List Cell) (p f : Cell) (k v : Nat)
      (fresh : h f.id = none) (pl : p.tag = Tag.live) (fl : f.tag = Tag.live)
      (fk : f.key = some k)
      (lower : rank p < k + 1) (upper : ∀ c rest, ys = c :: rest → k + 1 < rank c) :
      Move b (.edit k none (some v)) ⟨⟨h, xs ++ p :: ys⟩, vs⟩
        ⟨⟨insertHeap h p f ys, xs ++ p :: f :: ys⟩, put vs f.id (some v)⟩
  | splice (h : Heap) (vs : Table) (xs ys : List Cell) (c f : Cell) (k v : Nat) (mode : b = .pair)
      (fresh : h f.id = none) (cl : c.tag = Tag.live) (ck : c.key = some k)
      (fl : f.tag = Tag.live) (fk : f.key = some k) :
      Move b (.edit k (vs c.id) (some v)) ⟨⟨h, xs ++ c :: ys⟩, vs⟩
        ⟨⟨updateHeap h c f ys, xs ++ { c with tag := .updated } :: f :: ys⟩,
          put vs f.id (some v)⟩
  | mark (h : Heap) (vs : Table) (xs ys : List Cell) (c : Cell) (k : Nat) (cl : c.tag = Tag.live) (ck : c.key = some k)
      (claimed : b = .entry → vs c.id = none) :
      Move b (.edit k (vs c.id) none) ⟨⟨h, xs ++ c :: ys⟩, vs⟩
        ⟨⟨markHeap h c ys, xs ++ { c with tag := .deleted } :: ys⟩, vs⟩
  | value (s : Snapshot) (id k : Nat) (r : Record) (old : Nat) (new : Option Nat) (mode : b = .entry)
      (allocated : s.nodes.heap id = some r) (key : r.key = some k)
      (matched : s.slots id = some old) :
      Move b (.edit k (some old) new) s { s with slots := put s.slots id new }
  | snip (h : Heap) (vs : Table) (xs ys : List Cell) (p c : Cell) (pl : p.tag = Tag.live) (marked : c.tag ≠ Tag.live) :
      Move b .silent ⟨⟨h, xs ++ p :: c :: ys⟩, vs⟩
        ⟨⟨unlinkHeap h p ys, xs ++ p :: ys⟩, vs⟩
  | idle (s) : Move b .silent s s

theorem structural {b e s t} (move : Move b e s t) (sorted : PhysicalOrder s.nodes.chain) :
    s.nodes = t.nodes ∨ ∃ event, PhysicalStep 0 event s.nodes t.nodes := by
  cases move with
  | publish h vs xs ys p f k v fresh pl fl fk lower upper =>
    have bounds := insertion_bounds xs ys p k sorted lower upper
    have rk : rank f = k + 1 := by simp [rank, rankKey, fk]
    refine .inr ⟨_, .insert h xs ys p f k 0 fresh pl fl fk bounds.1 bounds.2
      (by rw [rk]; exact Nat.le_of_lt lower) ?_⟩
    intro c hc
    cases ys with
    | nil => simp at hc
    | cons d ds =>
      have lo := Nat.le_of_lt (upper d ds rfl)
      rw [rk]
      rcases List.mem_cons.mp hc with eq | tail
      · rwa [eq]
      · have ordered := (List.pairwise_cons.mp (List.pairwise_append.mp sorted).2.1).2
        exact Nat.le_trans lo ((List.pairwise_cons.mp ordered).1 c tail)
  | splice h vs xs ys c f k v mode fresh cl ck fl fk =>
    exact .inr ⟨_, .other (.update h xs ys c f k 0 fresh cl ck fl fk) (by simp)⟩
  | mark h vs xs ys c k cl ck _ =>
    exact .inr ⟨_, .other (.mark h xs ys c k 0 cl ck) (by simp)⟩
  | snip h vs xs ys p c pl marked =>
    exact .inr ⟨_, .other (.unlink h xs ys p c 0 pl marked) (by simp)⟩
  | value | idle => exact .inl rfl

theorem move_valid {b e s t} (move : Move b e s t) (valid : Valid b s) : Valid b t := by
  have structuralInv : Invariant t.nodes ∧ PhysicalOrder t.nodes.chain ∧
      LiveComplete t.nodes ∧ HasSentinel t.nodes.chain := by
    rcases structural move valid.sorted with eq | ⟨_, physical⟩
    · rw [← eq]
      exact ⟨valid.inv, valid.sorted, valid.complete, valid.head⟩
    have step := physicalStep_forget physical
    exact ⟨step_invariant step valid.inv, step_physical physical valid.sorted,
      step_liveComplete step valid.inv.1 valid.complete, step_sentinel step valid.head⟩
  obtain ⟨inv, sorted, complete, head⟩ := structuralInv
  refine ⟨inv, sorted, complete, head, ?_, ?_, ?_⟩
  · intro id r allocated nonzero
    have ordinary := valid.ordinary
    cases move with
    | publish h vs xs ys p f k v fresh pl fl fk below above =>
      have hp := ((represents_append h xs (p :: ys) none).mp valid.inv.1).2.1
      simp only [insertHeap, write, encode] at *
      grind
    | splice =>
      simp only [updateHeap, write, encode] at *
      grind
    | mark =>
      simp only [markHeap, write, encode] at *
      grind
    | snip h vs xs ys p c pl marked =>
      have hp := ((represents_append h xs (p :: c :: ys) none).mp valid.inv.1).2.1
      simp only [unlinkHeap, write, encode] at *
      grind
    | value | idle => exact ordinary id r allocated nonzero
  · intro mode id r allocated key
    have pair := valid.pair mode
    cases move with
    | publish h vs xs ys p f k v fresh pl fl fk below above =>
      have hp := ((represents_append h xs (p :: ys) none).mp valid.inv.1).2.1
      simp only [insertHeap, write, put, encode] at *
      grind
    | splice h vs xs ys c f k v _ fresh cl ck fl fk =>
      have hc := ((represents_append h xs (c :: ys) none).mp valid.inv.1).2.1
      simp only [updateHeap, write, put, encode] at *
      grind
    | mark h vs xs ys c k cl ck claimed =>
      have hc := ((represents_append h xs (c :: ys) none).mp valid.inv.1).2.1
      simp only [markHeap, write, encode] at *
      grind
    | snip h vs xs ys p c pl marked =>
      have hp := ((represents_append h xs (p :: c :: ys) none).mp valid.inv.1).2.1
      simp only [unlinkHeap, write, encode] at *
      grind
    | value => grind
    | idle => exact pair id r allocated key
  · intro mode id r allocated full
    have entry := valid.entry mode
    cases move with
    | publish =>
      simp only [insertHeap, write, put, encode] at *
      grind
    | splice => grind
    | mark =>
      simp only [markHeap, write, encode] at *
      grind
    | snip =>
      simp only [unlinkHeap, write, encode] at *
      grind
    | value =>
      simp only [put] at *
      grind
    | idle => exact entry id r allocated full

/-- In the value-CAS backend, a successful claim is irreversible on this
identity, even if a new carrier for the same key is subsequently published. -/
theorem claim_stable {b e s t id r} (move : Move b e s t)
    (allocated : s.nodes.heap id = some r) (claimed : s.slots id = none) :
    t.slots id = none := by
  cases move <;> grind [put]

/-- Factor a single live binding out of its unchanged context. -/
theorem lookup_focus (vs : Table) (xs ys : List Cell) (c : Cell) (k : Nat)
    (live : c.tag = .live) (key : c.key = some k) (absent : k ∉ visible xs) :
    lookup vs (xs ++ c :: ys) = put (lookup vs (xs ++ ys)) k (vs c.id) := by
  funext j
  by_cases eq : j = k
  · simp [lookup_append, lookup, live, key, eq, absent, put]
  · simp [lookup_append, lookup, live, key, put, eq, Ne.symm eq]

theorem lookup_skip (vs : Table) (xs ys : List Cell) (c : Cell) (dead : c.tag ≠ .live) :
    lookup vs (xs ++ c :: ys) = lookup vs (xs ++ ys) := by
  funext j
  simp [lookup_append, lookup, dead]

theorem put_twice (t : Table) (k : Nat) (a b : Option Nat) :
    put (put t k a) k b = put t k b := by
  funext j
  simp [put]
  split <;> simp_all

theorem put_absent (vs : Table) (k : Nat) (xs : List Cell) (absent : k ∉ visible xs) :
    put (lookup vs xs) k none = lookup vs xs := by
  funext j
  by_cases eq : j = k
  · simp [put, eq, lookup_absent absent]
  · simp [put, eq]

theorem edit_value {s : Snapshot} {id k r old new}
    (valid : Valid .entry s) (allocated : s.nodes.heap id = some r)
    (key : r.key = some k) (matched : s.slots id = some old) :
    Applies (.edit k (some old) new) (view s) (view {s with slots := put s.slots id new}) := by
  have live := valid.entry rfl id r allocated (by simp [matched])
  obtain ⟨xs, c, ys, chain, cid, cl, ck, _⟩ :=
    matching_window s.nodes id r.next r valid.inv.1 valid.complete allocated rfl live
  have bounds := focus_bounds (chain ▸ valid.inv.2) cl (ck.trans key)
  have frame := represents_focus s.nodes.heap xs ys c (chain ▸ valid.inv.1)
  refine ⟨(lookup_live valid.inv valid.complete allocated live key).trans matched, ?_⟩
  subst id
  simp only [view, chain, lookup_focus _ xs ys c k cl (ck.trans key) bounds.1,
    lookup_frame _ _ _ _ frame, put_twice]
  simp [put]

/-- The pre-state lookup supplies the old value, including the value won by
a remover. Helping an already claimed entry has no further logical effect. -/
theorem move_refines {b e s t} (move : Move b e s t) (valid : Valid b s) :
    Applies e (view s) (view t) := by
  cases move with
  | publish h vs xs ys p f k v fresh pl fl fk lower upper =>
    obtain ⟨below, above⟩ := insertion_bounds xs ys p k valid.sorted lower upper
    have lo : k ∉ visible (xs ++ [p]) := fun hk => (Nat.lt_irrefl k) (below k hk)
    have hi : k ∉ visible ys := fun hk => (Nat.lt_irrefl k) (above k hk)
    have frame := represents_fresh h _ valid.inv.1 f.id fresh
    have eq : xs ++ p :: ys = (xs ++ [p]) ++ ys := by simp
    have eq' : xs ++ p :: f :: ys = (xs ++ [p]) ++ f :: ys := by simp
    have absent : k ∉ visible (xs ++ p :: ys) := by rw [eq, visible_append]; simp [lo, hi]
    change lookup vs (xs ++ p :: ys) k = none ∧
      lookup (put vs f.id (some v)) (xs ++ p :: f :: ys) = put (lookup vs (xs ++ p :: ys)) k (some v)
    refine ⟨lookup_absent absent, ?_⟩
    rw [eq', lookup_focus _ _ _ f k fl fk lo, ← eq, lookup_frame _ _ _ _ frame]
    simp [put]
  | splice h vs xs ys c f k v mode fresh cl ck fl fk =>
    have bounds := focus_bounds valid.inv.2 cl ck
    have frame := represents_fresh h _ valid.inv.1 f.id fresh
    have unchanged : ∀ d ∈ xs ++ ys, d.id ≠ f.id := by
      intro d hd
      apply frame d
      simp only [List.mem_append, List.mem_cons] at *
      grind
    simp only [Applies, view, lookup_skip _ _ _ { c with tag := .updated } (by simp),
      lookup_focus _ xs ys c k cl ck bounds.1, lookup_focus _ xs ys f k fl fk bounds.1,
      lookup_frame _ _ _ _ unchanged, put_twice]
    simp [put]
  | mark h vs xs ys c k cl ck claimed =>
    have bounds := focus_bounds valid.inv.2 cl ck
    have absent : k ∉ visible (xs ++ ys) := by simp [visible_append, bounds.1, bounds.2]
    simp only [Applies, view, lookup_skip _ _ _ { c with tag := .deleted } (by simp),
      lookup_focus _ xs ys c k cl ck bounds.1, put_twice, put_absent _ _ _ absent]
    simp [put]
  | value s id k r old new mode allocated key matched =>
    subst b
    exact edit_value valid allocated key matched
  | snip h vs xs ys p c pl marked =>
    change lookup vs (xs ++ p :: ys) = lookup vs (xs ++ p :: c :: ys)
    simpa using (lookup_skip vs (xs ++ [p]) ys c marked).symm
  | idle => rfl

inductive Run (b : Backend) : Snapshot → List Change → Snapshot → Prop where
  | done (s) : Run b s [] s
  | next {s t u e es} (move : Move b e s t) (rest : Run b t es u) :
      Run b s (e :: es) u

inductive Sequential : Table → List Change → Table → Prop where
  | done (m) : Sequential m [] m
  | next {m n last e es} (step : Applies e m n) (rest : Sequential n es last) :
      Sequential m (e :: es) last

theorem run_refines {b s es t} (run : Run b s es t) (valid : Valid b s) :
    Valid b t ∧ Sequential (view s) es (view t) := by
  induction run with
  | done => exact ⟨valid, .done _⟩
  | next move rest ih =>
    obtain ⟨next, history⟩ := ih (move_valid move valid)
    exact ⟨next, .next (move_refines move valid) history⟩

theorem from_empty {b es t} (run : Run b empty es t) :
    Valid b t ∧ Sequential (fun _ => none) es (view t) :=
  run_refines run (empty_valid b)

theorem run_preserves {b s es t} (run : Run b s es t) (valid : Valid b s) :
    Preserves s.nodes.heap t.nodes.heap := by
  induction run with
  | done => exact preserves_refl _
  | next move rest ih =>
    have tail := ih (move_valid move valid)
    rcases structural move valid.sorted with eq | ⟨_, step⟩
    · rwa [eq]
    exact preserves_trans (step_preserves (physicalStep_forget step) valid.inv.1) tail

theorem no_revival {b s es t id r} (run : Run b s es t) (valid : Valid b s)
    (allocated : s.nodes.heap id = some r) (claimed : s.slots id = none) :
    t.slots id = none := by
  induction run generalizing r with
  | done => exact claimed
  | next move rest ih =>
    have retained := run_preserves (.next move (.done _)) valid id r allocated
    obtain ⟨_, record, _⟩ := retained
    exact ih (move_valid move valid) record (claim_stable move allocated claimed)

end Starfish.SkipList.Map
