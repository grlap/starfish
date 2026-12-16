import Starfish.SortedListTraversal

/-!
# Executable head-rooted traversal

Program counters separate the source's loads, mark recheck, and helping CAS.
Other threads can run between any two ticks. Saved pointers and words are local
data, never ghost-chain queries. This models the head-rooted search, not the
optional cursor/bucket hint or `unlink_marked_node`'s specialized recovery loop.
-/

namespace Starfish.SortedList.CAS

def Allocated (h : Heap) (ptr : Option Nat) : Prop :=
  ∀ id, ptr = some id → ∃ r, h id = some r

/-- Even links in detached frozen records still designate protected allocations. -/
def Closed (h : Heap) : Prop := ∀ id r, h id = some r → Allocated h r.next.ptr

theorem allocated_write (h : Heap) (ptr : Option Nat) (address : Nat) (r : Record)
    (allocated : Allocated h ptr) : Allocated (write h address r) ptr := by
  intro id hi
  by_cases eq : id = address
  · exact ⟨r, by simp [write, eq]⟩
  · obtain ⟨old, ho⟩ := allocated id hi
    exact ⟨old, by simp [write, eq, ho]⟩

theorem closed_write (h : Heap) (address : Nat) (r : Record) (closed : Closed h)
    (target : Allocated h r.next.ptr) : Closed (write h address r) := by
  intro id record hr
  by_cases eq : id = address
  · simp [write, eq] at hr
    subst record
    exact allocated_write h r.next.ptr address r target
  · have old : h id = some record := by simpa [write, eq] using hr
    exact allocated_write h record.next.ptr address r (closed id record old)

theorem represented_first_allocated (h : Heap) (xs : List Cell)
    (rep : Represents h xs none) : Allocated h (first xs) := by
  intro id hi
  cases xs with
  | nil => simp [first] at hi
  | cons c cs =>
    have eq : c.id = id := Option.some.inj hi
    exact ⟨encode c (first cs), eq ▸ rep.1⟩

theorem step_closed {thread event s s'} (step : Step thread event s s')
    (rep : Represents s.heap s.chain none) (closed : Closed s.heap) : Closed s'.heap := by
  cases step with
  | insert h before after pred fresh key thread af pl fl fk b a =>
    have tail := ((represents_append h before (pred :: after) none).mp rep).2.2
    have c := closed_write h fresh.id (encode fresh (first after)) closed
      (represented_first_allocated h after tail)
    exact closed_write _ pred.id (encode pred (some fresh.id)) c
      (by intro id hi; have eq := Option.some.inj hi; subst id
          exact ⟨encode fresh (first after), by simp [write]⟩)
  | mark h before after victim key thread vl vk =>
    exact closed_write h victim.id _ closed
      (represented_first_allocated h after
        ((represents_append h before (victim :: after) none).mp rep).2.2)
  | unlink h before after pred victim thread pl vm =>
    exact closed_write h pred.id _ closed
      (represented_first_allocated h after
        ((represents_append h before (pred :: victim :: after) none).mp rep).2.2.2)
  | update h before after victim fresh key thread af vl vk fl fk =>
    have tail := ((represents_append h before (victim :: after) none).mp rep).2.2
    have c := closed_write h fresh.id (encode fresh (first after)) closed
      (represented_first_allocated h after tail)
    exact closed_write _ victim.id (encode { victim with tag := .updated } (some fresh.id)) c
      (by intro id hi; have eq := Option.some.inj hi; subst id
          exact ⟨encode fresh (first after), by simp [write]⟩)
  | failed h chain a spurious allocated failure =>
    simpa only [failed_cas_preserves_heap h a spurious failure] using closed

theorem initial_closed : Closed initial.heap := by
  intro id r hr next hn
  by_cases eq : id = 0
  · simp [initial, write, eq] at hr
    subst r
    simp [encode] at hn
  · simp [initial, write, eq] at hr

theorem execution_closed {events s last} (run : Execution events s last)
    (rep : Represents s.heap s.chain none) (closed : Closed s.heap) : Closed last.heap := by
  induction run with
  | done => exact closed
  | next step rest ih => exact ih (step_represents step rep) (step_closed step rep closed)

inductive SearchPC where
  | start
  | inspect (pred : Nat) (curr : Option Nat)
  | recheck (pred curr : Nat)
  | help (pred curr : Nat) (saved : Word)
  | found (pred : Nat) (curr : Option Nat)
  | fault -- total-function diagnostic; excluded by the safety theorem
  deriving DecidableEq, Repr

/-- Exactly one load or helping CAS per tick. Immutable-key comparisons are
grouped with the load that supplies the protected node record. -/
def searchTick (h : Heap) (key thread : Nat) : SearchPC → Heap × SearchPC
  | .start => match h 0 with
    | none => (h, .fault)
    | some r => (h, .inspect 0 r.next.ptr)
  | .inspect pred none => (h, .found pred none)
  | .inspect pred (some curr) => match h curr with
    | none => (h, .fault)
    | some r =>
      if r.next.tag ≠ .live then (h, .help pred curr r.next)
      else match r.key with
        | some k => if key ≤ k then (h, .recheck pred curr)
          else (h, .inspect curr r.next.ptr)
        | none => (h, .inspect curr r.next.ptr)
  | .recheck pred curr => match h curr with
    | none => (h, .fault)
    | some r => if r.next.tag ≠ .live then (h, .start)
      else (h, .found pred (some curr))
  | .help pred curr saved =>
    let result := execute h ⟨thread, pred, ⟨some curr, .live⟩, ⟨saved.ptr, .live⟩⟩ false
    if result.2 = .success then (result.1, .inspect pred saved.ptr)
    else (result.1, .start)
  | .found pred curr => (h, .found pred curr)
  | .fault => (h, .fault)

def Below (h : Heap) (key pred : Nat) : Prop :=
  ∃ r, h pred = some r ∧ rankKey r.key < key + 1

def AtLeast (h : Heap) (key curr : Nat) : Prop :=
  ∃ r k, h curr = some r ∧ r.key = some k ∧ key ≤ k

/-- Facts recorded by traversal comparisons, including the exact frozen word
used by a later helping attempt. Current adjacency is deliberately absent. -/
def SearchFacts (h : Heap) (key : Nat) : SearchPC → Prop
  | .start => True
  | .inspect pred curr => Below h key pred ∧ Allocated h curr
  | .recheck pred curr => Below h key pred ∧ AtLeast h key curr
  | .help pred curr saved => Below h key pred ∧
    ∃ r, h curr = some r ∧ r.next = saved ∧ saved.tag ≠ .live
  | .found pred curr => Below h key pred ∧ ∀ id, curr = some id → AtLeast h key id
  | .fault => False

theorem preserves_below {h h' key pred} (stable : Preserves h h')
    (below : Below h key pred) : Below h' key pred := by
  obtain ⟨r, hr, hk⟩ := below
  obtain ⟨r', hr', sameKey, _⟩ := stable pred r hr
  exact ⟨r', hr', by simpa only [sameKey] using hk⟩

theorem preserves_atLeast {h h' key curr} (stable : Preserves h h')
    (upper : AtLeast h key curr) : AtLeast h' key curr := by
  obtain ⟨r, k, hr, hk, bound⟩ := upper
  obtain ⟨r', hr', sameKey, _⟩ := stable curr r hr
  exact ⟨r', k, hr', sameKey.trans hk, bound⟩

theorem preserves_allocated {h h' ptr} (stable : Preserves h h')
    (allocated : Allocated h ptr) : Allocated h' ptr := by
  intro id hi
  obtain ⟨r, hr⟩ := allocated id hi
  obtain ⟨r', hr', _, _⟩ := stable id r hr
  exact ⟨r', hr'⟩

/-- Arbitrary interference preserves saved traversal facts, without refreshing
the thread's pointers or rerunning any comparisons. -/
theorem preserves_searchFacts {h h' key pc} (stable : Preserves h h')
    (facts : SearchFacts h key pc) : SearchFacts h' key pc := by
  cases pc with
  | start => trivial
  | inspect pred curr => exact ⟨preserves_below stable facts.1, preserves_allocated stable facts.2⟩
  | recheck pred curr => exact ⟨preserves_below stable facts.1, preserves_atLeast stable facts.2⟩
  | help pred curr saved =>
    obtain ⟨below, r, hr, word, marked⟩ := facts
    obtain ⟨r', hr', _, frozen⟩ := stable curr r hr
    have eq := frozen (by simpa only [word] using marked)
    exact ⟨preserves_below stable below, r', hr', by simpa only [eq] using word, marked⟩
  | found pred curr => exact ⟨preserves_below stable facts.1,
      fun id hi => preserves_atLeast stable (facts.2 id hi)⟩
  | fault => exact facts

/-- Helping requires only a saved frozen successor and a current CAS result.
The current predecessor/victim adjacency is a conclusion of this theorem. -/
theorem help_step (s : State) (pred curr thread : Nat) (saved : Word)
    (inv : Invariant s) (live : LiveComplete s)
    (predAllocated : ∃ r, s.heap pred = some r)
    (victim : ∃ r, s.heap curr = some r ∧ r.next = saved ∧ saved.tag ≠ .live) :
    ∃ next, Step thread .silent s next ∧
      next.heap = (execute s.heap ⟨thread, pred, ⟨some curr, .live⟩, ⟨saved.ptr, .live⟩⟩).1 := by
  let attempt : Attempt := ⟨thread, pred, ⟨some curr, .live⟩, ⟨saved.ptr, .live⟩⟩
  by_cases success : (execute s.heap attempt).2 = .success
  · obtain ⟨r, hr⟩ := predAllocated
    have matched : r.next = attempt.expected := by
      by_cases eq : r.next = attempt.expected
      · exact eq
      · simp [execute, show s.heap attempt.address = some r from hr, eq] at success
    obtain ⟨before, p, after, chain, pid, pl, _, tail⟩ :=
      matching_window s pred attempt.expected r inv.1 live hr matched rfl
    cases after with
    | nil => simp [attempt, first] at tail
    | cons v rest =>
      have vid : v.id = curr := Option.some.inj tail
      have rep : Represents s.heap (before ++ p :: v :: rest) none := chain ▸ inv.1
      have vr := ((represents_append s.heap before (p :: v :: rest) none).mp rep).2.2.1
      obtain ⟨observed, ho, hw, hm⟩ := victim
      rw [vid, ho] at vr
      have eq := Option.some.inj vr
      have vm : v.tag ≠ .live := by
        have tags := congrArg (fun r : Record => r.next.tag) eq
        have marked : observed.next.tag ≠ .live := by simpa only [hw] using hm
        change observed.next.tag = v.tag at tags
        rw [← tags]
        exact marked
      have nextptr : first rest = saved.ptr :=
        (congrArg (fun r : Record => r.next.ptr) eq).symm.trans (congrArg Word.ptr hw)
      let next : State := ⟨unlinkHeap s.heap p rest, before ++ p :: rest⟩
      have st : Step thread .silent s next := by
        simpa only [← chain] using Step.unlink s.heap before rest p v thread pl vm
      refine ⟨next, st, ?_⟩
      have cas := unlink_is_cas s.heap before rest p v thread rep pl
      simpa only [pid, vid, nextptr] using (congrArg Prod.fst cas).symm
  · exact ⟨_, Step.failed s.heap s.chain attempt false predAllocated success, rfl⟩

/-- One real traversal tick either stutters or performs exactly a permitted
helping unlink. Saved comparison facts and safe dereferences are preserved. -/
theorem search_tick_safe (s : State) (key thread : Nat) (pc : SearchPC)
    (inv : Invariant s) (live : LiveComplete s) (closed : Closed s.heap)
    (head : HasSentinel s.chain) (facts : SearchFacts s.heap key pc) :
    ∃ next : State, (next = s ∨ PhysicalStep thread .silent s next) ∧
      next.heap = (searchTick s.heap key thread pc).1 ∧
      SearchFacts next.heap key (searchTick s.heap key thread pc).2 := by
  cases pc with
  | start =>
    cases hc : s.chain with
    | nil => simp [hc, HasSentinel] at head
    | cons c cs =>
      have hh : c.id = 0 ∧ c.key = none ∧ c.tag = .live := by simpa [hc, HasSentinel] using head
      have hr : s.heap 0 = some (encode c (first cs)) := by
        have r := inv.1
        rw [hc] at r
        simpa only [hh.1] using r.1
      refine ⟨s, Or.inl rfl, by simp [searchTick, hr], ?_⟩
      simp only [searchTick, hr, SearchFacts]
      exact ⟨⟨encode c (first cs), hr, by simp [encode, hh.2.1, rankKey]⟩, closed 0 _ hr⟩
  | inspect pred curr =>
    cases curr with
    | none => exact ⟨s, Or.inl rfl, rfl, facts.1, by simp⟩
    | some curr =>
      obtain ⟨r, hr⟩ := facts.2 curr rfl
      refine ⟨s, Or.inl rfl, ?_, ?_⟩
      · simp only [searchTick, hr]
        split
        · rfl
        · cases r.key <;> simp
          split <;> rfl
      · simp only [searchTick, hr]
        split
        next marked => exact ⟨facts.1, r, hr, rfl, marked⟩
        next =>
          cases rk : r.key with
          | none =>
            simp only [SearchFacts]
            exact ⟨⟨r, hr, by simp [rk, rankKey]⟩, closed curr r hr⟩
          | some k =>
            dsimp only
            by_cases upper : key ≤ k
            · simp only [if_pos upper, SearchFacts]
              exact ⟨facts.1, r, k, hr, rk, upper⟩
            · simp only [if_neg upper, SearchFacts]
              exact ⟨⟨r, hr, by simp only [rk, rankKey]; omega⟩, closed curr r hr⟩
  | recheck pred curr =>
    obtain ⟨r, k, hr, hk, bound⟩ := facts.2
    refine ⟨s, Or.inl rfl, ?_, ?_⟩
    · simp only [searchTick, hr]; split <;> rfl
    · simp only [searchTick, hr]
      split
      · trivial
      · refine ⟨facts.1, ?_⟩
        intro id hi
        have eq := Option.some.inj hi
        subst id
        exact ⟨r, k, hr, hk, bound⟩
  | help pred curr saved =>
    obtain ⟨pr, hpr, bound⟩ := facts.1
    obtain ⟨vr, hvr, word, marked⟩ := facts.2
    obtain ⟨next, st, heap⟩ := help_step s pred curr thread saved inv live ⟨pr, hpr⟩
      ⟨vr, hvr, word, marked⟩
    have stable := step_preserves st inv.1
    refine ⟨next, Or.inr (.other st (by intro k; simp)), ?_, ?_⟩
    · simp only [searchTick]; split <;> exact heap
    · simp only [searchTick]
      split
      · exact ⟨preserves_below stable ⟨pr, hpr, bound⟩,
          preserves_allocated stable (word ▸ closed curr vr hvr)⟩
      · trivial
  | found pred curr => exact ⟨s, Or.inl rfl, rfl, facts⟩
  | fault => exact False.elim facts

def SafeSearch (s : State) (key : Nat) (pc : SearchPC) : Prop :=
  Invariant s ∧ LiveComplete s ∧ Closed s.heap ∧ HasSentinel s.chain ∧
    PhysicalOrder s.chain ∧ SearchFacts s.heap key pc

/-- Interference is restricted to the already proved mutation protocol. A
local tick has an executable heap/PC result and a ghost simulation witness.
`search_tick_enabled` derives that witness; it is not an enabling oracle. -/
inductive SearchMove (key thread : Nat) : State → SearchPC → State → SearchPC → Prop where
  | tick {s next pc pc'}
      (machine : searchTick s.heap key thread pc = (next.heap, pc'))
      (simulation : next = s ∨ PhysicalStep thread .silent s next) :
      SearchMove key thread s pc next pc'
  | interference {s next pc other event} (step : PhysicalStep other event s next) :
      SearchMove key thread s pc next pc

theorem search_tick_enabled {s key thread pc} (safe : SafeSearch s key pc) :
    ∃ next pc', SearchMove key thread s pc next pc' := by
  obtain ⟨next, sim, heap, _⟩ := search_tick_safe s key thread pc
    safe.1 safe.2.1 safe.2.2.1 safe.2.2.2.1 safe.2.2.2.2.2
  refine ⟨next, (searchTick s.heap key thread pc).2, .tick ?_ sim⟩
  exact Prod.ext heap.symm rfl

/-- Representation uniqueness makes the ghost result independent of which
simulation witness is chosen by a tick. -/
theorem safe_same_heap_same_chain (s t : State) (si : Invariant s) (ti : Invariant t)
    (sh : HasSentinel s.chain) (th : HasSentinel t.chain) (heap : s.heap = t.heap) :
    s.chain = t.chain := by
  apply represents_unique s.heap s.chain t.chain si.1 (heap ▸ ti.1)
  have root : ∀ xs, HasSentinel xs → first xs = some 0 := by
    intro xs hx
    cases xs with
    | nil => contradiction
    | cons c cs => simp [first, hx.1]
  rw [root s.chain sh, root t.chain th]

theorem search_move_safe {s next key thread pc pc'} (move : SearchMove key thread s pc next pc')
    (safe : SafeSearch s key pc) : SafeSearch next key pc' := by
  obtain ⟨inv, live, closed, head, sorted, facts⟩ := safe
  cases move with
  | interference step =>
    have st := physicalStep_forget step
    exact ⟨step_invariant st inv, step_liveComplete st inv.1 live,
      step_closed st inv.1 closed, step_sentinel st head, step_physical step sorted,
      preserves_searchFacts (step_preserves st inv.1) facts⟩
  | tick machine simulation =>
    have structural : Invariant next ∧ LiveComplete next ∧ Closed next.heap ∧
        HasSentinel next.chain ∧ PhysicalOrder next.chain := by
      rcases simulation with eq | st
      · simpa only [eq] using And.intro inv ⟨live, closed, head, sorted⟩
      · have step := physicalStep_forget st
        exact ⟨step_invariant step inv, step_liveComplete step inv.1 live,
          step_closed step inv.1 closed, step_sentinel step head, step_physical st sorted⟩
    obtain ⟨derived, _, heap, df⟩ := search_tick_safe s key thread pc inv live closed head facts
    have same : derived.heap = next.heap := heap.trans (congrArg Prod.fst machine)
    have npc : (searchTick s.heap key thread pc).2 = pc' := congrArg Prod.snd machine
    exact ⟨structural.1, structural.2.1, structural.2.2.1, structural.2.2.2.1,
      structural.2.2.2.2, by simpa only [same, npc] using df⟩

inductive SearchRun (key thread : Nat) : State → SearchPC → State → SearchPC → Prop where
  | done (s pc) : SearchRun key thread s pc s pc
  | next {s mid last pc pc' pc''} (move : SearchMove key thread s pc mid pc')
      (rest : SearchRun key thread mid pc' last pc'') : SearchRun key thread s pc last pc''

theorem search_run_safe {s last key thread pc pc'} (run : SearchRun key thread s pc last pc')
    (safe : SafeSearch s key pc) : SafeSearch last key pc' := by
  induction run with
  | done => exact safe
  | next move rest ih => exact ih (search_move_safe move safe)

theorem search_run_never_faults {s last key thread pc pc'}
    (run : SearchRun key thread s pc last pc') (safe : SafeSearch s key pc) : pc' ≠ .fault := by
  intro eq
  have facts := (search_run_safe run safe).2.2.2.2.2
  rw [eq] at facts
  exact facts

/-- A returned traversal window, the client's duplicate-key comparison, and a
matching live predecessor word imply the old abstract insertion premises.
No current chain position or global bound is supplied by the calling thread. -/
theorem found_insert_safe (s : State) (key thread pred : Nat) (curr : Option Nat)
    (fresh : Cell) (safe : SafeSearch s key (.found pred curr))
    (different : ∀ id r, curr = some id → s.heap id = some r → r.key ≠ some key)
    (freshAbsent : s.heap fresh.id = none) (freshLive : fresh.tag = .live)
    (freshKey : fresh.key = some key)
    (matched : ∀ r, s.heap pred = some r → r.next = ⟨curr, .live⟩) :
    ∃ next, PhysicalStep thread (.insert key) s next ∧ Invariant next ∧
      execute (write s.heap fresh.id (encode fresh curr))
        ⟨thread, pred, ⟨curr, .live⟩, ⟨some fresh.id, .live⟩⟩ = (next.heap, .success) := by
  obtain ⟨r, hr, lower⟩ := safe.2.2.2.2.2.1
  have upper : ∀ id record, curr = some id → s.heap id = some record → key + 1 < rankKey record.key := by
    intro id record ptr allocated
    obtain ⟨observed, k, ho, hk, bound⟩ := safe.2.2.2.2.2.2 id ptr
    have eq : observed = record := Option.some.inj (ho.symm.trans allocated)
    subst observed
    have ne := different id record ptr allocated
    have differentKey : k ≠ key := by intro eq; exact ne (hk.trans (congrArg some eq))
    simp only [hk, rankKey]
    omega
  obtain ⟨before, p, after, chain, pid, pl, pk, tail⟩ :=
    matching_window s pred ⟨curr, .live⟩ r safe.1.1 safe.2.1 hr (matched r hr) rfl
  have rep : Represents s.heap (before ++ p :: after) none := chain ▸ safe.1.1
  have sorted : PhysicalOrder (before ++ p :: after) := chain ▸ safe.2.2.2.2.1
  have lo : rank p < key + 1 := by simpa only [rank, pk] using lower
  have hi : ∀ c rest, after = c :: rest → key + 1 < rank c := by
    intro c rest eq
    have htail := ((represents_append s.heap before (p :: after) none).mp rep).2.2
    rw [eq] at htail
    exact upper c.id (encode c (first rest)) (by simpa [eq, first] using tail.symm) htail.1
  have bounds := insertion_bounds before after p key sorted lo hi
  have freshRank : rank fresh = key + 1 := by simp [rank, freshKey, rankKey]
  have allUpper : ∀ c ∈ after, rank fresh ≤ rank c := by
    intro c hc
    cases after with
    | nil => simp at hc
    | cons a rest =>
      have firstBound := hi a rest rfl
      have suffix := (List.pairwise_cons.mp (List.pairwise_append.mp sorted).2.1).2
      rcases List.mem_cons.mp hc with eq | hm
      · rw [eq, freshRank]; omega
      · have ordered := (List.pairwise_cons.mp suffix).1 c hm
        rw [freshRank]; omega
  let next : State := ⟨insertHeap s.heap p fresh after, before ++ p :: fresh :: after⟩
  have st : PhysicalStep thread (.insert key) s next := by
    have step := PhysicalStep.insert s.heap before after p fresh key thread freshAbsent pl
      freshLive freshKey bounds.1 bounds.2 (by omega) allUpper
    simpa only [← chain] using step
  refine ⟨next, st, step_invariant (physicalStep_forget st) safe.1, ?_⟩
  have distinct := represents_fresh s.heap _ rep fresh.id freshAbsent p (by simp)
  simpa only [pid, tail] using insert_is_cas s.heap before after p fresh thread rep pl distinct.symm

end Starfish.SortedList.CAS
