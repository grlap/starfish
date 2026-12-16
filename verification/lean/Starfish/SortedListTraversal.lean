import Starfish.SortedListCAS

/-!
# Persistent observations and traversal validation

This layer derives live-address reachability and preservation of saved keys and
frozen words from the mutation rules. These are temporal properties: an old
observation is not silently replaced by a fresh traversal window. The heap is
still sequentially consistent and non-reclaiming; private unpublished nodes are
not part of the shared heap between steps.
-/

namespace Starfish.SortedList.CAS

/-- Every shared, unmarked allocation is on the root chain. Detached records
may remain allocated, but must be frozen. -/
def LiveComplete (s : State) : Prop :=
  ∀ id r, s.heap id = some r → r.next.tag = .live →
    ∃ c ∈ s.chain, c.id = id

/-- Published keys never change; once marked, the entire outgoing word freezes.
This is about all allocations, including nodes no longer root-reachable. -/
def Preserves (h h' : Heap) : Prop :=
  ∀ id r, h id = some r → ∃ r', h' id = some r' ∧ r'.key = r.key ∧
    (r.next.tag ≠ .live → r' = r)

theorem preserves_refl (h : Heap) : Preserves h h := by
  intro id r hr
  exact ⟨r, hr, rfl, fun _ => rfl⟩

theorem preserves_trans {h h' h'' : Heap}
    (a : Preserves h h') (b : Preserves h' h'') : Preserves h h'' := by
  intro id r hr
  obtain ⟨r', hr', hk, hf⟩ := a id r hr
  obtain ⟨r'', hr'', hk', hf'⟩ := b id r' hr'
  refine ⟨r'', hr'', hk'.trans hk, ?_⟩
  intro frozen
  have eq := hf frozen
  subst r'
  exact hf' frozen

theorem step_preserves {thread event s s'} (step : Step thread event s s')
    (rep : Represents s.heap s.chain none) : Preserves s.heap s'.heap := by
  cases step with
  | insert h before after pred fresh key thread freshAbsent predLive fl fk below above =>
    have hp := ((represents_append h before (pred :: after) none).mp rep).2.1
    intro id r hr
    change h id = some r at hr
    have nf : id ≠ fresh.id := by intro eq; simp_all
    by_cases ep : id = pred.id
    · subst id
      have er := Option.some.inj (hr.symm.trans hp)
      subst r
      refine ⟨encode pred (some fresh.id), by simp [insertHeap, write], rfl, ?_⟩
      simp [encode, predLive]
    · exact ⟨r, by simp [insertHeap, write, ep, nf, hr], rfl, fun _ => rfl⟩
  | mark h before after victim key thread vl vk =>
    have hv := ((represents_append h before (victim :: after) none).mp rep).2.1
    intro id r hr
    change h id = some r at hr
    by_cases ev : id = victim.id
    · subst id
      have er := Option.some.inj (hr.symm.trans hv)
      subst r
      refine ⟨encode { victim with tag := .deleted } (first after),
        by simp [markHeap, write], rfl, ?_⟩
      simp [encode, vl]
    · exact ⟨r, by simp [markHeap, write, ev, hr], rfl, fun _ => rfl⟩
  | unlink h before after pred victim thread pl vm =>
    have hp := ((represents_append h before (pred :: victim :: after) none).mp rep).2.1
    intro id r hr
    change h id = some r at hr
    by_cases ep : id = pred.id
    · subst id
      have er := Option.some.inj (hr.symm.trans hp)
      subst r
      refine ⟨encode pred (first after), by simp [unlinkHeap, write], rfl, ?_⟩
      simp [encode, pl]
    · exact ⟨r, by simp [unlinkHeap, write, ep, hr], rfl, fun _ => rfl⟩
  | update h before after victim fresh key thread freshAbsent vl vk fl fk =>
    have hv := ((represents_append h before (victim :: after) none).mp rep).2.1
    intro id r hr
    change h id = some r at hr
    have nf : id ≠ fresh.id := by intro eq; simp_all
    by_cases ev : id = victim.id
    · subst id
      have er := Option.some.inj (hr.symm.trans hv)
      subst r
      refine ⟨encode { victim with tag := .updated } (some fresh.id),
        by simp [updateHeap, write], rfl, ?_⟩
      simp [encode, vl]
    · exact ⟨r, by simp [updateHeap, write, ev, nf, hr], rfl, fun _ => rfl⟩
  | failed h chain a spurious allocated failure =>
    simpa only [failed_cas_preserves_heap h a spurious failure] using preserves_refl h

theorem step_liveComplete {thread event s s'} (step : Step thread event s s')
    (rep : Represents s.heap s.chain none) (live : LiveComplete s) : LiveComplete s' := by
  cases step with
  | insert h before after pred fresh key thread freshAbsent pl fl fk below above =>
    intro id r hr rl
    by_cases ep : id = pred.id
    · exact ⟨pred, by simp, ep.symm⟩
    by_cases ef : id = fresh.id
    · exact ⟨fresh, by simp, ef.symm⟩
    have old : h id = some r := by simpa [insertHeap, write, ep, ef] using hr
    obtain ⟨c, hc, cid⟩ := live id r old rl
    exact ⟨c, by simp only [List.mem_append, List.mem_cons] at *; grind, cid⟩
  | mark h before after victim key thread vl vk =>
    intro id r hr rl
    have ev : id ≠ victim.id := by
      intro eq
      subst id
      simp [markHeap, write] at hr
      subst r
      simp [encode] at rl
    have old : h id = some r := by simpa [markHeap, write, ev] using hr
    obtain ⟨c, hc, cid⟩ := live id r old rl
    exact ⟨c, by simp only [List.mem_append, List.mem_cons] at *; grind, cid⟩
  | unlink h before after pred victim thread pl vm =>
    intro id r hr rl
    by_cases ep : id = pred.id
    · exact ⟨pred, by simp, ep.symm⟩
    have old : h id = some r := by simpa [unlinkHeap, write, ep] using hr
    have ev : id ≠ victim.id := by
      intro eq
      have hv := ((represents_append h before (pred :: victim :: after) none).mp rep).2.2.1
      rw [eq, hv] at old
      have er := Option.some.inj old
      subst r
      exact vm rl
    obtain ⟨c, hc, cid⟩ := live id r old rl
    exact ⟨c, by simp only [List.mem_append, List.mem_cons] at *; grind, cid⟩
  | update h before after victim fresh key thread freshAbsent vl vk fl fk =>
    intro id r hr rl
    have ev : id ≠ victim.id := by
      intro eq
      subst id
      simp [updateHeap, write] at hr
      subst r
      simp [encode] at rl
    by_cases ef : id = fresh.id
    · exact ⟨fresh, by simp, ef.symm⟩
    have old : h id = some r := by simpa [updateHeap, write, ev, ef] using hr
    obtain ⟨c, hc, cid⟩ := live id r old rl
    exact ⟨c, by simp only [List.mem_append, List.mem_cons] at *; grind, cid⟩
  | failed h chain a spurious allocated failure =>
    simpa only [failed_cas_preserves_heap h a spurious failure] using live

theorem initial_liveComplete : LiveComplete initial := by
  intro id r hr _
  by_cases eq : id = 0
  · exact ⟨sentinel, by simp [initial], eq.symm⟩
  · simp [initial, write, eq] at hr

theorem execution_preserves {events s last} (run : Execution events s last)
    (rep : Represents s.heap s.chain none) : Preserves s.heap last.heap := by
  induction run with
  | done => exact preserves_refl _
  | next step rest ih =>
    exact preserves_trans (step_preserves step rep) (ih (step_represents step rep))

theorem execution_liveComplete {events s last} (run : Execution events s last)
    (rep : Represents s.heap s.chain none) (live : LiveComplete s) : LiveComplete last := by
  induction run with
  | done => exact live
  | next step rest ih =>
    exact ih (step_represents step rep) (step_liveComplete step rep live)

/-- A matching full word validates current root reachability, even when the
attempt's saved address and expected word came from an older traversal. -/
theorem matching_live_word_reachable (s : State) (a : Attempt) (r : Record)
    (rep : Represents s.heap s.chain none) (live : LiveComplete s)
    (allocated : s.heap a.address = some r) (matched : r.next = a.expected)
    (expectedLive : a.expected.tag = .live) :
    Reachable s.heap (first s.chain) a.address := by
  obtain ⟨c, hc, cid⟩ := live a.address r allocated (matched ▸ expectedLive)
  exact (reachable_iff_mem _ _ _ rep).mpr (List.mem_map.mpr ⟨c, hc, cid⟩)

/-- Saved marked words remain exact, not just marked, across any number of
other threads' mutations. This validates a helper's cached bypass successor. -/
theorem saved_marked_word_stable {events s last id r}
    (run : Execution events s last) (rep : Represents s.heap s.chain none)
    (observed : s.heap id = some r) (marked : r.next.tag ≠ .live) :
    last.heap id = some r := by
  obtain ⟨r', hr', _, frozen⟩ := execution_preserves run rep id r observed
  simpa only [frozen marked] using hr'

/-- Extract a current chain window from a validated word, rather than supplying
the window as a premise to the caller. -/
theorem matching_window (s : State) (id : Nat) (expected : Word) (r : Record)
    (rep : Represents s.heap s.chain none) (live : LiveComplete s)
    (allocated : s.heap id = some r) (matched : r.next = expected)
    (unmarked : expected.tag = .live) :
    ∃ before pred after, s.chain = before ++ pred :: after ∧
      pred.id = id ∧ pred.tag = .live ∧ pred.key = r.key ∧ first after = expected.ptr := by
  obtain ⟨c, hc, cid⟩ := live id r allocated (matched ▸ unmarked)
  obtain ⟨before, after, chain⟩ := List.append_of_mem hc
  have hr := ((represents_append s.heap before (c :: after) none).mp (chain ▸ rep)).2.1
  rw [cid, allocated] at hr
  have eq := Option.some.inj hr
  refine ⟨before, c, after, chain, cid, ?_, ?_, ?_⟩
  · simpa [encode] using (congrArg (fun r : Record => r.next.tag) eq).symm.trans
      ((congrArg Word.tag matched).trans unmarked)
  · exact (congrArg Record.key eq).symm
  · exact (congrArg (fun r : Record => r.next.ptr) eq).symm.trans (congrArg Word.ptr matched)

/-- Rank zero belongs to sentinels, not to ordinary key zero. Physical ordering
is non-strict: UPDATE temporarily links two distinct identities of one key. -/
def rankKey : Option Nat → Nat
  | none => 0
  | some key => key + 1

def rank (c : Cell) : Nat := rankKey c.key

def PhysicalOrder (xs : List Cell) : Prop :=
  xs.Pairwise (fun a b => rank a ≤ rank b)

theorem visible_origin (xs : List Cell) (key : Nat) (hm : key ∈ visible xs) :
    ∃ c ∈ xs, c.key = some key ∧ c.tag = .live := by
  induction xs with
  | nil => simp [visible] at hm
  | cons c cs ih =>
    simp only [visible] at hm
    split at hm
    next live =>
      cases hk : c.key with
      | none =>
        simp only [hk] at hm
        obtain ⟨x, hx, hkey, htag⟩ := ih hm
        exact ⟨x, by simp [hx], hkey, htag⟩
      | some k =>
        simp only [hk, List.mem_cons] at hm
        rcases hm with eq | hm
        · exact ⟨c, by simp, by simpa [eq] using hk, live⟩
        · obtain ⟨x, hx, hkey, htag⟩ := ih hm
          exact ⟨x, by simp [hx], hkey, htag⟩
    next =>
      obtain ⟨x, hx, hkey, htag⟩ := ih hm
      exact ⟨x, by simp [hx], hkey, htag⟩

/-- Physical ordering turns two local key comparisons into the global visible
inequalities required by the abstract insertion theorem. Marked nodes do not
have to become live again for this argument. -/
theorem insertion_bounds (before after : List Cell) (pred : Cell) (key : Nat)
    (sorted : PhysicalOrder (before ++ pred :: after))
    (lower : rank pred < key + 1)
    (upper : ∀ curr rest, after = curr :: rest → key + 1 < rank curr) :
    (∀ k ∈ visible (before ++ [pred]), k < key) ∧
    (∀ k ∈ visible after, key < k) := by
  have parts := List.pairwise_append.mp sorted
  have suffix := List.pairwise_cons.mp parts.2.1
  constructor
  · intro k hk
    obtain ⟨c, hc, ck, _⟩ := visible_origin _ _ hk
    have bound : rank c ≤ rank pred := by
      rcases List.mem_append.mp hc with hb | hp
      · exact parts.2.2 c hb pred (by simp)
      · have eq : c = pred := by simpa using hp
        simp [eq]
    have cr : rank c = k + 1 := by simp [rank, rankKey, ck]
    rw [cr] at bound
    omega
  · intro k hk
    obtain ⟨c, hc, ck, _⟩ := visible_origin _ _ hk
    cases after with
    | nil => simp at hc
    | cons curr rest =>
      have lo := upper curr rest rfl
      have bound : rank curr ≤ rank c := by
        rcases List.mem_cons.mp hc with eq | hm
        · simp [eq]
        · exact (List.pairwise_cons.mp suffix.2).1 c hm
      have cr : rank c = k + 1 := by simp [rank, rankKey, ck]
      rw [cr] at bound
      omega

/-- The remaining physical-order insertion premise is local: lower predecessor
key and upper successor key. No global visible-key window is assumed. -/
theorem validated_insert (s : State) (predId : Nat) (savedNext : Option Nat)
    (predRecord : Record) (fresh : Cell) (key thread : Nat)
    (inv : Invariant s) (live : LiveComplete s) (sorted : PhysicalOrder s.chain)
    (allocated : s.heap predId = some predRecord)
    (matched : predRecord.next = ⟨savedNext, .live⟩)
    (lower : rankKey predRecord.key < key + 1)
    (upper : ∀ id r, savedNext = some id → s.heap id = some r → key + 1 < rankKey r.key)
    (freshAbsent : s.heap fresh.id = none) (freshLive : fresh.tag = .live)
    (freshKey : fresh.key = some key) :
    ∃ next : State, Step thread (.insert key) s next ∧ Invariant next ∧
      execute (write s.heap fresh.id (encode fresh savedNext))
        ⟨thread, predId, ⟨savedNext, .live⟩, ⟨some fresh.id, .live⟩⟩ false =
        (next.heap, .success) := by
  obtain ⟨before, pred, after, chain, pid, pl, pk, tail⟩ :=
    matching_window s predId ⟨savedNext, .live⟩ predRecord inv.1 live allocated matched rfl
  have rep : Represents s.heap (before ++ pred :: after) none := chain ▸ inv.1
  have bounds := insertion_bounds before after pred key (chain ▸ sorted)
    (by simpa [rank, pk] using lower) (by
      intro curr rest eq
      have hr := ((represents_append s.heap before (pred :: after) none).mp rep).2.2
      rw [eq] at hr
      have ptr : savedNext = some curr.id := by simpa [eq, first] using tail.symm
      exact upper curr.id (encode curr (first rest)) ptr hr.1)
  let next : State := ⟨insertHeap s.heap pred fresh after, before ++ pred :: fresh :: after⟩
  have step : Step thread (.insert key) s next := by
    have h := Step.insert s.heap before after pred fresh key thread freshAbsent pl
      freshLive freshKey bounds.1 bounds.2
    simpa only [← chain] using h
  refine ⟨next, step, step_invariant step inv, ?_⟩
  have distinct := represents_fresh s.heap _ rep fresh.id freshAbsent pred (by simp)
  simpa only [pid, tail] using insert_is_cas s.heap before after pred fresh thread rep pl distinct.symm

/-- Ordering of physical (including marked) nodes is preserved by an insertion
whose two local comparisons bound the newly published key. -/
theorem physical_insert (before after : List Cell) (pred fresh : Cell)
    (sorted : PhysicalOrder (before ++ pred :: after))
    (lower : rank pred ≤ rank fresh)
    (upper : ∀ c ∈ after, rank fresh ≤ rank c) :
    PhysicalOrder (before ++ pred :: fresh :: after) := by
  simp only [PhysicalOrder, List.pairwise_append, List.pairwise_cons,
    List.mem_cons, forall_eq_or_imp] at *
  grind

theorem physical_mark (before after : List Cell) (victim : Cell) (tag : Tag)
    (sorted : PhysicalOrder (before ++ victim :: after)) :
    PhysicalOrder (before ++ { victim with tag := tag } :: after) := by
  simpa [PhysicalOrder, List.pairwise_append, List.pairwise_cons, rank] using sorted

theorem physical_unlink (before after : List Cell) (pred victim : Cell)
    (sorted : PhysicalOrder (before ++ pred :: victim :: after)) :
    PhysicalOrder (before ++ pred :: after) := by
  simp only [PhysicalOrder, List.pairwise_append, List.pairwise_cons,
    List.mem_cons, forall_eq_or_imp] at *
  grind

theorem physical_update (before after : List Cell) (victim fresh : Cell)
    (sameKey : fresh.key = victim.key)
    (sorted : PhysicalOrder (before ++ victim :: after)) :
    PhysicalOrder (before ++ { victim with tag := .updated } :: fresh :: after) := by
  have hr : rank fresh = rank victim := by simp [rank, sameKey]
  have h := physical_insert before after victim fresh sorted (by omega)
    (by simpa only [hr] using (List.pairwise_cons.mp (List.pairwise_append.mp sorted).2.1).1)
  exact physical_mark before (fresh :: after) victim .updated h

/-- Additional *pre-state* physical inequalities for the original mutation
relation. Other mutations need no added order premise. -/
inductive PhysicalStep : Nat → Event → State → State → Prop where
  | insert (h : Heap) (before after : List Cell) (pred fresh : Cell) (key thread : Nat)
      (allocatedFresh : h fresh.id = none)
      (predLive : pred.tag = .live) (freshLive : fresh.tag = .live)
      (freshKey : fresh.key = some key)
      (below : ∀ k ∈ visible (before ++ [pred]), k < key)
      (above : ∀ k ∈ visible after, key < k)
      (lower : rank pred ≤ rank fresh) (upper : ∀ c ∈ after, rank fresh ≤ rank c) :
      PhysicalStep thread (.insert key) ⟨h, before ++ pred :: after⟩
        ⟨insertHeap h pred fresh after, before ++ pred :: fresh :: after⟩
  | other {thread event s s'} (step : Step thread event s s')
      (notInsert : ∀ key, event ≠ .insert key) : PhysicalStep thread event s s'

theorem physicalStep_forget {thread event s s'} (step : PhysicalStep thread event s s') :
    Step thread event s s' := by
  cases step with
  | insert h before after pred fresh key thread af pl fl fk b a lo hi =>
    exact Step.insert h before after pred fresh key thread af pl fl fk b a
  | other step noInsert => exact step

theorem step_physical {thread event s s'} (step : PhysicalStep thread event s s')
    (sorted : PhysicalOrder s.chain) : PhysicalOrder s'.chain := by
  cases step with
  | insert h before after pred fresh key thread af pl fl fk b a lo hi =>
    exact physical_insert _ _ _ _ sorted lo hi
  | other step noInsert =>
    cases step with
    | insert => exact False.elim (noInsert _ rfl)
    | mark => exact physical_mark _ _ _ _ sorted
    | unlink => exact physical_unlink _ _ _ _ sorted
    | update h before after victim fresh key thread freshAbsent vl vk fl fk =>
      exact physical_update before after victim fresh (fk.trans vk.symm) sorted
    | failed => exact sorted

/-- A proof-relevant execution recording physical insertion checks. This is
still a mutation trace, not yet an execution of the whole public API. -/
inductive PhysicalExecution : List Event → State → State → Prop where
  | done (s : State) : PhysicalExecution [] s s
  | next {thread event events s mid last} (step : PhysicalStep thread event s mid)
      (rest : PhysicalExecution events mid last) :
      PhysicalExecution (event :: events) s last

theorem physicalExecution_forget {events s last} (run : PhysicalExecution events s last) :
    Execution events s last := by
  induction run with
  | done => exact .done _
  | next step rest ih => exact .next (physicalStep_forget step) ih

theorem physicalExecution_sorted {events s last} (run : PhysicalExecution events s last)
    (sorted : PhysicalOrder s.chain) : PhysicalOrder last.chain := by
  induction run with
  | done => exact sorted
  | next step rest ih => exact ih (step_physical step sorted)

theorem physicalExecution_from_empty {events last} (run : PhysicalExecution events initial last) :
    Invariant last ∧ LiveComplete last ∧ PhysicalOrder last.chain ∧
      visible last.chain = abstractRun events [] := by
  have execution := physicalExecution_forget run
  have inv := execution_from_empty execution
  exact ⟨inv.1, execution_liveComplete execution initial_invariant.1 initial_liveComplete,
    physicalExecution_sorted run (by simp [initial, PhysicalOrder]), inv.2.2.2.2⟩

/-- A stale candidate is safe to delete if its full unmarked word still
matches. Current reachability is derived, not assumed from the earlier search. -/
theorem validated_mark (s : State) (id key thread : Nat) (saved : Option Nat) (r : Record)
    (inv : Invariant s) (live : LiveComplete s) (record : s.heap id = some r)
    (keyEq : r.key = some key) (matched : r.next = ⟨saved, .live⟩) :
    ∃ next, PhysicalStep thread (.erase key) s next ∧ Invariant next ∧
      execute s.heap ⟨thread, id, ⟨saved, .live⟩, ⟨saved, .deleted⟩⟩ = (next.heap, .success) := by
  obtain ⟨before, victim, after, chain, vid, vl, vk, tail⟩ :=
    matching_window s id ⟨saved, .live⟩ r inv.1 live record matched rfl
  have rep : Represents s.heap (before ++ victim :: after) none := chain ▸ inv.1
  let next : State := ⟨markHeap s.heap victim after, before ++ { victim with tag := .deleted } :: after⟩
  have st : Step thread (.erase key) s next := by
    simpa only [← chain] using Step.mark s.heap before after victim key thread vl (vk.trans keyEq)
  exact ⟨next, .other st (by intro k; simp), step_invariant st inv,
    by simpa only [vid, tail] using mark_is_cas s.heap before after victim thread rep vl⟩

/-- UPDATE uses the same current-word validation as DELETE, but publishes a
same-key fresh identity. Values are still outside this key-set abstraction. -/
theorem validated_update (s : State) (id key thread : Nat) (saved : Option Nat)
    (r : Record) (fresh : Cell) (inv : Invariant s) (live : LiveComplete s)
    (record : s.heap id = some r) (keyEq : r.key = some key)
    (matched : r.next = ⟨saved, .live⟩) (freshAbsent : s.heap fresh.id = none)
    (freshLive : fresh.tag = .live) (freshKey : fresh.key = some key) :
    ∃ next, PhysicalStep thread .silent s next ∧ Invariant next ∧
      execute (write s.heap fresh.id (encode fresh saved))
        ⟨thread, id, ⟨saved, .live⟩, ⟨some fresh.id, .updated⟩⟩ = (next.heap, .success) := by
  obtain ⟨before, victim, after, chain, vid, vl, vk, tail⟩ :=
    matching_window s id ⟨saved, .live⟩ r inv.1 live record matched rfl
  have rep : Represents s.heap (before ++ victim :: after) none := chain ▸ inv.1
  let next : State := ⟨updateHeap s.heap victim fresh after,
    before ++ { victim with tag := .updated } :: fresh :: after⟩
  have st : Step thread .silent s next := by
    simpa only [← chain] using Step.update s.heap before after victim fresh key thread freshAbsent
      vl (vk.trans keyEq) freshLive freshKey
  have distinct := represents_fresh s.heap _ rep fresh.id freshAbsent victim (by simp)
  exact ⟨next, .other st (by intro k; simp), step_invariant st inv,
    by simpa only [vid, tail] using update_is_cas s.heap before after victim fresh thread rep vl distinct.symm⟩

/-- Once any thread wins DELETE or UPDATE marking, every later attempt on the
same allocation that expects a live word fails. This does not assume the node
is still on the root chain, nor that the later expected pointer is unchanged. -/
theorem marked_allocation_has_no_second_winner {events s last id r}
    (run : Execution events s last) (rep : Represents s.heap s.chain none)
    (markedRecord : s.heap id = some r) (marked : r.next.tag ≠ .live)
    (attempt : Attempt) (address : attempt.address = id) (expectsLive : attempt.expected.tag = .live) :
    execute last.heap attempt false = (last.heap, .mismatch r.next) := by
  have stable := saved_marked_word_stable run rep markedRecord marked
  exact frozen_predecessor_rejects_cas last.heap attempt r (by simpa only [address] using stable)
    marked expectsLive

end Starfish.SortedList.CAS
