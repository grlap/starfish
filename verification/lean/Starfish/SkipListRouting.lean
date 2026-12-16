import Starfish.SortedListReachability

/-!
# Shared routing levels, including equal-key zombies

A routing level is not an abstract set: two unmarked upper slots may have the
same key while one node is logically deleted at level zero. Consequently this
model uses non-strict physical order, not `Ordered (visible chain)`.
The heap contains published slots only; unpublished stores are outside it.
Identities are never reused, and all levels consult one immutable key directory.
Pointer words are sequentially consistent and detached records remain allocated.
-/

namespace Starfish.SkipList.Routing

open Starfish.SortedList.CAS

def Keys (directory : Nat → Option Nat) (h : Heap) : Prop :=
  ∀ id r, h id = some r → r.key = directory id

structure Valid (directory : Nat → Option Nat) (s : State) : Prop where
  represented : Represents s.heap s.chain none
  live : LiveComplete s
  sorted : PhysicalOrder s.chain
  keys : Keys directory s.heap

/-- The label identifies the newly published slot, if any. Quiescent cleanup
will exclude publication of its victim, including at previously absent levels. -/
inductive Move (directory : Nat → Option Nat) : Option Nat → State → State → Prop where
  | publish (h : Heap) (before after : List Cell) (pred fresh : Cell)
      (absent : h fresh.id = none) (predLive : pred.tag = .live)
      (freshLive : fresh.tag = .live) (key : fresh.key = directory fresh.id)
      (lower : rank pred ≤ rank fresh) (upper : ∀ c ∈ after, rank fresh ≤ rank c) :
      Move directory (some fresh.id) ⟨h, before ++ pred :: after⟩
        ⟨insertHeap h pred fresh after, before ++ pred :: fresh :: after⟩
  | mark (h : Heap) (before after : List Cell) (victim : Cell) (key : Nat)
      (live : victim.tag = .live) (ordinary : victim.key = some key) :
      Move directory none ⟨h, before ++ victim :: after⟩
        ⟨markHeap h victim after, before ++ { victim with tag := .deleted } :: after⟩
  /-- Atomic Pair replacement at level zero. The old identity remains in
  the chain until a later bypass. Only the replacement is newly published. -/
  | splice (h : Heap) (before after : List Cell) (victim fresh : Cell) (key : Nat)
      (absent : h fresh.id = none) (live : victim.tag = .live)
      (oldKey : victim.key = some key) (freshLive : fresh.tag = .live)
      (freshKey : fresh.key = some key) (named : fresh.key = directory fresh.id) :
      Move directory (some fresh.id) ⟨h, before ++ victim :: after⟩
        ⟨updateHeap h victim fresh after, before ++ { victim with tag := .updated } :: fresh :: after⟩
  | snip (h : Heap) (before after : List Cell) (pred victim : Cell)
      (live : pred.tag = .live) (marked : victim.tag ≠ .live) :
      Move directory none ⟨h, before ++ pred :: victim :: after⟩
        ⟨unlinkHeap h pred after, before ++ pred :: after⟩
  | idle (s : State) : Move directory none s s

theorem move_represents {directory label s next} (move : Move directory label s next)
    (rep : Represents s.heap s.chain none) : Represents next.heap next.chain none := by
  cases move with
  | publish h before after pred fresh absent pl fl key lo hi =>
    have hn := represents_fresh h _ rep fresh.id absent
    exact insert_represents h before after pred fresh rep
      (Ne.symm (hn pred (by simp))) (represents_focus h before after pred rep)
      (fun x hx => hn x (by simp only [List.mem_append, List.mem_cons] at *; grind))
  | mark h before after victim key live ordinary =>
    exact step_represents (.mark h before after victim key 0 live ordinary) rep
  | splice h xs ys v f k new vl vk fl fk _ =>
    exact step_represents (.update h xs ys v f k 0 new vl vk fl fk) rep
  | snip h before after pred victim live marked =>
    exact step_represents (.unlink h before after pred victim 0 live marked) rep
  | idle => exact rep

theorem move_preserves {directory label s next} (move : Move directory label s next)
    (rep : Represents s.heap s.chain none) : Preserves s.heap next.heap := by
  cases move with
  | publish h before after pred fresh absent pl fl key lo hi =>
    have hp := ((represents_append h before (pred :: after) none).mp rep).2.1
    intro id r hr
    change h id = some r at hr
    have nf : id ≠ fresh.id := by intro eq; simp_all
    by_cases ep : id = pred.id
    · subst id
      have er := Option.some.inj (hr.symm.trans hp)
      subst r
      refine ⟨encode pred (some fresh.id), by simp [insertHeap, write], rfl, ?_⟩
      simp [encode, pl]
    · exact ⟨r, by simp [insertHeap, write, ep, nf, hr], rfl, fun _ => rfl⟩
  | mark h before after victim key live ordinary =>
    exact step_preserves (.mark h before after victim key 0 live ordinary) rep
  | splice h xs ys v f k new vl vk fl fk _ =>
    exact step_preserves (.update h xs ys v f k 0 new vl vk fl fk) rep
  | snip h before after pred victim live marked =>
    exact step_preserves (.unlink h before after pred victim 0 live marked) rep
  | idle => exact preserves_refl _

theorem move_live {directory label s next} (move : Move directory label s next)
    (rep : Represents s.heap s.chain none) (live : LiveComplete s) : LiveComplete next := by
  cases move with
  | publish h before after pred fresh absent pl fl key lo hi =>
    intro id r hr rl
    by_cases ep : id = pred.id
    · exact ⟨pred, by simp, ep.symm⟩
    by_cases ef : id = fresh.id
    · exact ⟨fresh, by simp, ef.symm⟩
    have old : h id = some r := by simpa [insertHeap, write, ep, ef] using hr
    obtain ⟨c, hc, cid⟩ := live id r old rl
    exact ⟨c, by simp only [List.mem_append, List.mem_cons] at *; grind, cid⟩
  | mark h before after victim key vl ordinary =>
    exact step_liveComplete (.mark h before after victim key 0 vl ordinary) rep live
  | splice h xs ys v f k new vl vk fl fk _ =>
    exact step_liveComplete (.update h xs ys v f k 0 new vl vk fl fk) rep live
  | snip h before after pred victim pl marked =>
    exact step_liveComplete (.unlink h before after pred victim 0 pl marked) rep live
  | idle => exact live

theorem move_keys {directory label s next} (move : Move directory label s next)
    (rep : Represents s.heap s.chain none) (keys : Keys directory s.heap) :
    Keys directory next.heap := by
  cases move with
  | publish h before after pred fresh absent pl fl key lo hi =>
    have hp := ((represents_append h before (pred :: after) none).mp rep).2.1
    intro id r hr
    by_cases ep : id = pred.id
    · subst id; simp [insertHeap, write] at hr; subst r
      exact keys pred.id (encode pred (first after)) hp
    by_cases ef : id = fresh.id
    · subst id; simp [insertHeap, write, ep] at hr; subst r; exact key
    · exact keys id r (by simpa [insertHeap, write, ep, ef] using hr)
  | mark h before after victim key vl ordinary =>
    have hv := ((represents_append h before (victim :: after) none).mp rep).2.1
    intro id r hr
    by_cases eq : id = victim.id
    · subst id; simp [markHeap, write] at hr; subst r
      exact keys victim.id (encode victim (first after)) hv
    · exact keys id r (by simpa [markHeap, write, eq] using hr)
  | splice h xs ys v f k new vl vk fl fk named =>
    have hv := ((represents_append h xs (v :: ys) none).mp rep).2.1
    intro id r hr
    by_cases old : id = v.id
    · subst id
      simp [updateHeap, write] at hr
      subst r
      exact keys v.id (encode v (first ys)) hv
    by_cases fresh : id = f.id
    · subst id
      simp [updateHeap, write, old] at hr
      subst r
      exact named
    exact keys id r (by simpa [updateHeap, write, old, fresh] using hr)
  | snip h before after pred victim pl marked =>
    have hp := ((represents_append h before (pred :: victim :: after) none).mp rep).2.1
    intro id r hr
    by_cases eq : id = pred.id
    · subst id; simp [unlinkHeap, write] at hr; subst r
      exact keys pred.id (encode pred (first (victim :: after))) hp
    · exact keys id r (by simpa [unlinkHeap, write, eq] using hr)
  | idle => exact keys

theorem move_valid {directory label s next} (move : Move directory label s next)
    (valid : Valid directory s) : Valid directory next := by
  refine ⟨move_represents move valid.represented, move_live move valid.represented valid.live,
    ?_, move_keys move valid.represented valid.keys⟩
  cases move with
  | publish h before after pred fresh absent pl fl key lo hi =>
    exact physical_insert before after pred fresh valid.sorted lo hi
  | mark => exact physical_mark _ _ _ _ valid.sorted
  | splice _ _ _ _ _ _ _ _ vk _ fk _ => exact physical_update _ _ _ _ (fk.trans vk.symm) valid.sorted
  | snip => exact physical_unlink _ _ _ _ valid.sorted
  | idle => exact valid.sorted

/-- No root resurrection after quiescence, even if this identity was never
published at this particular level. No prior allocation premise is needed. -/
theorem move_no_resurrection {directory label s next target}
    (move : Move directory label s next) (quiet : label ≠ some target)
    (member : target ∈ next.chain.map Cell.id) : target ∈ s.chain.map Cell.id := by
  cases move with
  | publish =>
    simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at *
    grind
  | mark => simpa using member
  | splice =>
    simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at *
    grind
  | snip =>
    simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at *
    grind
  | idle => exact member

/-- A successful CAS derives the current adjacency from the full-word match.
Neither a fresh traversal window nor strict key uniqueness is assumed. -/
theorem successful_snip {directory s pred target thread saved}
    (valid : Valid directory s)
    (predAllocated : ∃ r, s.heap pred = some r)
    (victim : ∃ r, s.heap target = some r ∧ r.next = saved ∧ saved.tag ≠ .live)
    (success : (execute s.heap
      ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).2 = .success) :
    ∃ next, Move directory none s next ∧
      next.heap = (execute s.heap
        ⟨thread, pred, ⟨some target, .live⟩, ⟨saved.ptr, .live⟩⟩).1 ∧
      target ∉ next.chain.map Cell.id := by
  obtain ⟨r, hr⟩ := predAllocated
  have matched : r.next = ⟨some target, .live⟩ := by
    by_cases eq : r.next = ⟨some target, .live⟩
    · exact eq
    · simp [execute, hr, eq] at success
  obtain ⟨before, p, after, chain, pid, pl, _, tail⟩ :=
    matching_window s pred _ r valid.represented valid.live hr matched rfl
  cases after with
  | nil => simp [first] at tail
  | cons v rest =>
    have vid : v.id = target := Option.some.inj tail
    have rep : Represents s.heap (before ++ p :: v :: rest) none := chain ▸ valid.represented
    have vr := ((represents_append s.heap before (p :: v :: rest) none).mp rep).2.2.1
    obtain ⟨observed, ho, hw, hm⟩ := victim
    rw [vid, ho] at vr
    have eq := Option.some.inj vr
    have vm : v.tag ≠ .live := by
      have tags := congrArg (fun r : Record => r.next.tag) eq
      have marked : observed.next.tag ≠ .live := by simpa only [hw] using hm
      change observed.next.tag = v.tag at tags
      rw [← tags]; exact marked
    have nextptr : first rest = saved.ptr :=
      (congrArg (fun r : Record => r.next.ptr) eq).symm.trans (congrArg Word.ptr hw)
    let next : State := ⟨unlinkHeap s.heap p rest, before ++ p :: rest⟩
    have st : Move directory none s next := by
      simpa only [← chain] using Move.snip (directory := directory) s.heap before rest p v pl vm
    refine ⟨next, st, ?_, ?_⟩
    · have cas := unlink_is_cas s.heap before rest p v thread rep pl
      simpa only [pid, vid, nextptr] using (congrArg Prod.fst cas).symm
    · have absent := unlinked_unreachable s.heap before rest p v rep
      rw [reachable_iff_mem _ _ _ (move_represents st valid.represented), vid] at absent
      exact absent

end Starfish.SkipList.Routing
