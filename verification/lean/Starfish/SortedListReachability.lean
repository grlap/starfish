import Starfish.SortedListSearch

/-!
# Persistent paths and unlink recovery

A saved predecessor can become detached. Merely proving that live nodes are
reachable does not justify early retirement through a frozen predecessor. This
file proves the stronger temporal path property: an old path to an allocated
target persists for as long as that target remains on the root chain.
-/

namespace Starfish.SortedList.CAS

theorem reachable_trans {h start middle target}
    (left : Reachable h start middle) (right : Reachable h (some middle) target) :
    Reachable h start target := by
  induction left with
  | here => exact right
  | next record rest ih => exact .next record (ih right)

/-- Transport an old path when every changed outgoing edge can be replaced by
a path to its old successor (as in insertion and UPDATE publication). -/
theorem reachable_transport {h h' start target}
    (edges : ∀ id r, h id = some r → ∀ target,
      Reachable h' r.next.ptr target → Reachable h' (some id) target)
    (path : Reachable h start target) : Reachable h' start target := by
  induction path with
  | here id => exact .here id
  | next record rest ih => exact edges _ _ record _ ih

theorem insert_paths (h : Heap) (pred fresh : Cell) (after : List Cell)
    (freshAbsent : h fresh.id = none) (distinct : fresh.id ≠ pred.id)
    (predRecord : h pred.id = some (encode pred (first after)))
    {start target} (path : Reachable h start target) :
    Reachable (insertHeap h pred fresh after) start target := by
  apply reachable_transport _ path
  intro id r hr target tail
  have nf : id ≠ fresh.id := by intro eq; rw [eq, freshAbsent] at hr; contradiction
  by_cases ep : id = pred.id
  · subst id
    have eq := Option.some.inj (hr.symm.trans predRecord)
    subst r
    apply Reachable.next (r := encode pred (some fresh.id)) (by simp [insertHeap, write])
    exact .next (r := encode fresh (first after)) (by simp [insertHeap, write, distinct]) tail
  · exact .next (by simpa [insertHeap, write, ep, nf] using hr) tail

theorem update_paths (h : Heap) (victim fresh : Cell) (after : List Cell)
    (freshAbsent : h fresh.id = none) (distinct : fresh.id ≠ victim.id)
    (victimRecord : h victim.id = some (encode victim (first after)))
    {start target} (path : Reachable h start target) :
    Reachable (updateHeap h victim fresh after) start target := by
  apply reachable_transport _ path
  intro id r hr target tail
  have nf : id ≠ fresh.id := by intro eq; rw [eq, freshAbsent] at hr; contradiction
  by_cases ev : id = victim.id
  · subst id
    have eq := Option.some.inj (hr.symm.trans victimRecord)
    subst r
    apply Reachable.next (r := encode { victim with tag := .updated } (some fresh.id))
      (by simp [updateHeap, write])
    exact .next (r := encode fresh (first after)) (by simp [updateHeap, write, distinct]) tail
  · exact .next (by simpa [updateHeap, write, ev, nf] using hr) tail

/-- Snipping one node preserves every old path to every *other* target, even
paths starting at already detached records. The victim record is not freed. -/
theorem unlink_other_paths (h : Heap) (pred victim : Cell) (after : List Cell)
    (distinct : victim.id ≠ pred.id)
    (predRecord : h pred.id = some (encode pred (some victim.id)))
    (victimRecord : h victim.id = some (encode victim (first after)))
    {start target} (other : target ≠ victim.id) (path : Reachable h start target) :
    Reachable (unlinkHeap h pred after) start target := by
  induction path with
  | here id => exact .here id
  | @next id target r hr rest ih =>
    by_cases ep : id = pred.id
    · subst id
      have eq := Option.some.inj (hr.symm.trans predRecord)
      subst r
      cases ih other with
      | here => exact False.elim (other rfl)
      | next vr tail =>
        have stable : unlinkHeap h pred after victim.id = some (encode victim (first after)) := by
          simp [unlinkHeap, write, distinct, victimRecord]
        have eq := Option.some.inj (vr.symm.trans stable)
        subst eq
        exact .next (r := encode pred (first after)) (by simp [unlinkHeap, write]) tail
    · exact .next (by simpa [unlinkHeap, write, ep] using hr) (ih other)

theorem step_paths_to_retained {thread event s next start target}
    (step : Step thread event s next) (rep : Represents s.heap s.chain none)
    (retained : target ∈ next.chain.map Cell.id) (path : Reachable s.heap start target) :
    Reachable next.heap start target := by
  cases step with
  | insert h before after pred fresh key thread af pl fl fk b a =>
    have distinct := represents_fresh h _ rep fresh.id af pred (by simp)
    exact insert_paths h pred fresh after af distinct.symm
      ((represents_append h before (pred :: after) none).mp rep).2.1 path
  | mark h before after victim key thread vl vk =>
    have vr := ((represents_append h before (victim :: after) none).mp rep).2.1
    apply reachable_transport _ path
    intro id r hr target tail
    by_cases ev : id = victim.id
    · subst id
      have eq := Option.some.inj (hr.symm.trans vr)
      subst r
      exact .next (r := encode { victim with tag := .deleted } (first after))
        (by simp [markHeap, write]) tail
    · exact .next (by simpa [markHeap, write, ev] using hr) tail
  | unlink h before after pred victim thread pl vm =>
    have focus := represents_focus h before (victim :: after) pred rep
    have records := ((represents_append h before (pred :: victim :: after) none).mp rep).2
    have other : target ≠ victim.id := by
      intro eq
      obtain ⟨c, hc, cid⟩ := List.mem_map.mp retained
      have vf := represents_focus h (before ++ [pred]) after victim (by simpa using rep)
      exact vf c (by simpa using hc) (cid.trans eq)
    exact unlink_other_paths h pred victim after (focus victim (by simp)) records.1 records.2.1 other path
  | update h before after victim fresh key thread af vl vk fl fk =>
    have distinct := represents_fresh h _ rep fresh.id af victim (by simp)
    exact update_paths h victim fresh after af distinct.symm
      ((represents_append h before (victim :: after) none).mp rep).2.1 path
  | failed h chain a spurious allocated failure =>
    simpa only [failed_cas_preserves_heap h a spurious failure] using path

/-- A previously allocated identity cannot reappear on the root chain: only
fresh allocation introduces identities; the other operations only retain or
remove them. This is the no-reuse premise needed by the temporal proof. -/
theorem step_old_membership {thread event s next id r}
    (step : Step thread event s next) (old : s.heap id = some r)
    (member : id ∈ next.chain.map Cell.id) : id ∈ s.chain.map Cell.id := by
  cases step with
  | insert h before after pred fresh key thread af pl fl fk b a =>
    have nf : id ≠ fresh.id := by intro eq; simp_all
    simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at *
    grind
  | mark => simpa using member
  | unlink =>
    simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at *
    grind
  | update h before after victim fresh key thread af vl vk fl fk =>
    have nf : id ≠ fresh.id := by intro eq; simp_all
    simp only [List.map_append, List.map_cons, List.mem_append, List.mem_cons] at *
    grind
  | failed => exact member

theorem execution_old_membership {events s last id r}
    (run : Execution events s last) (rep : Represents s.heap s.chain none)
    (old : s.heap id = some r) (member : id ∈ last.chain.map Cell.id) :
    id ∈ s.chain.map Cell.id := by
  induction run generalizing r with
  | done => exact member
  | next step rest ih =>
    obtain ⟨r', hr', _, _⟩ := step_preserves step rep id r old
    exact step_old_membership step old (ih (step_represents step rep) hr' member)

/-- Temporal in-edge continuity: a saved path still reaches its old target
while that target remains on the root chain, even after the path's starting
node has itself been marked and detached. -/
theorem execution_paths_to_retained {events s last start target r}
    (run : Execution events s last) (rep : Represents s.heap s.chain none)
    (old : s.heap target = some r) (retained : target ∈ last.chain.map Cell.id)
    (path : Reachable s.heap start target) : Reachable last.heap start target := by
  induction run generalizing r with
  | done => exact path
  | next step rest ih =>
    obtain ⟨r', hr', _, _⟩ := step_preserves step rep target r old
    have mid := execution_old_membership rest (step_represents step rep) hr' retained
    exact ih (step_represents step rep) hr' retained (step_paths_to_retained step rep mid path)

/-- The null-successor early return in unlink recovery is justified by an old
observed predecessor edge, not by assuming that the predecessor stayed live. -/
theorem null_after_saved_edge_unreachable {events s last pred victim pr vr now}
    (run : Execution events s last) (inv : Invariant s)
    (distinct : pred ≠ victim) (predObserved : s.heap pred = some pr)
    (edge : pr.next.ptr = some victim) (victimObserved : s.heap victim = some vr)
    (predNow : last.heap pred = some now) (nullNow : now.next.ptr = none) :
    ¬Reachable last.heap (first last.chain) victim := by
  intro rootPath
  have lastRep := (execution_refines run inv).1.1
  have retained := (reachable_iff_mem _ _ _ lastRep).mp rootPath
  have oldPath : Reachable s.heap (some pred) victim :=
    .next predObserved (edge ▸ Reachable.here victim)
  have preserved := execution_paths_to_retained run inv.1 victimObserved retained oldPath
  cases preserved with
  | here => exact distinct rfl
  | next hr tail =>
    have eq := Option.some.inj (hr.symm.trans predNow)
    subst eq
    rw [nullNow] at tail
    cases tail

/-- All allocated links are nondecreasing, including links owned by detached
records. Root-chain ordering alone would not justify a stale-path key test. -/
def HeapOrder (h : Heap) : Prop :=
  ∀ id r target next, h id = some r → r.next.ptr = some target → h target = some next →
    rankKey r.key ≤ rankKey next.key

theorem heapOrder_write (h : Heap) (address : Nat) (record : Record)
    (closed : Closed h) (ordered : HeapOrder h)
    (sameKey : ∀ old, h address = some old → record.key = old.key)
    (newEdge : ∀ target next, record.next.ptr = some target → h target = some next →
      rankKey record.key ≤ rankKey next.key) : HeapOrder (write h address record) := by
  intro id r target next hr edge hn
  by_cases source : id = address
  · simp [write, source] at hr
    subst r
    by_cases dest : target = address
    · simp [write, dest] at hn
      subst next
      exact Nat.le_refl _
    · exact newEdge target next edge (by simpa [write, dest] using hn)
  · have oldSource : h id = some r := by simpa [write, source] using hr
    by_cases dest : target = address
    · obtain ⟨old, ho⟩ := closed id r oldSource target edge
      have bound := ordered id r target old oldSource edge ho
      simp [write, dest] at hn
      subst next
      rw [sameKey old (dest ▸ ho)]
      exact bound
    · exact ordered id r target next oldSource edge (by simpa [write, dest] using hn)

theorem ordered_tail_target (h : Heap) (pred : Cell) (after : List Cell)
    (rep : Represents h after none) (sorted : PhysicalOrder (pred :: after)) :
    ∀ target next, first after = some target → h target = some next →
      rank pred ≤ rankKey next.key := by
  intro target next hp hn
  cases after with
  | nil => simp [first] at hp
  | cons c cs =>
    have id : c.id = target := Option.some.inj hp
    have eq := Option.some.inj (hn.symm.trans (id ▸ rep.1))
    subst next
    exact (List.pairwise_cons.mp sorted).1 c (by simp)

theorem step_heapOrder {thread event s next} (step : PhysicalStep thread event s next)
    (rep : Represents s.heap s.chain none) (closed : Closed s.heap)
    (ordered : HeapOrder s.heap) (physical : PhysicalOrder s.chain) : HeapOrder next.heap := by
  cases step with
  | insert h before after pred fresh key thread af pl fl fk b a lower upper =>
    have parts := ((represents_append h before (pred :: after) none).mp rep).2
    have distinct : fresh.id ≠ pred.id := by intro eq; rw [eq, parts.1] at af; contradiction
    have initialized := heapOrder_write h fresh.id (encode fresh (first after)) closed ordered
      (by intro old ho; rw [af] at ho; contradiction) (by
        intro target next ptr hn
        cases after with
        | nil => simp [encode, first] at ptr
        | cons c cs =>
          have id : c.id = target := Option.some.inj ptr
          have eq := Option.some.inj (hn.symm.trans (id ▸ parts.2.1))
          subst next
          exact upper c (by simp))
    have initClosed := closed_write h fresh.id (encode fresh (first after)) closed
      (represented_first_allocated h after parts.2)
    have predOld : write h fresh.id (encode fresh (first after)) pred.id =
        some (encode pred (first after)) := by simp [write, distinct.symm, parts.1]
    exact heapOrder_write _ pred.id (encode pred (some fresh.id)) initClosed initialized
      (by intro old ho; have eq := Option.some.inj (ho.symm.trans predOld); subst old; rfl)
      (by intro target next ptr hn
          have id : fresh.id = target := Option.some.inj ptr
          rw [← id] at hn
          simp [write] at hn
          subst next
          exact lower)
  | other step notInsert =>
    cases step with
    | insert => exact False.elim (notInsert _ rfl)
    | mark h before after victim key thread vl vk =>
      have old := ((represents_append h before (victim :: after) none).mp rep).2.1
      exact heapOrder_write h victim.id _ closed ordered
        (by intro r hr; have eq := Option.some.inj (hr.symm.trans old); subst r; rfl)
        (by intro target next ptr hn
            exact ordered victim.id (encode victim (first after)) target next old ptr hn)
    | unlink h before after pred victim thread pl vm =>
      have parts := ((represents_append h before (pred :: victim :: after) none).mp rep).2
      have sorted := physical_unlink before after pred victim physical
      exact heapOrder_write h pred.id _ closed ordered
        (by intro r hr; have eq := Option.some.inj (hr.symm.trans parts.1); subst r; rfl)
        (ordered_tail_target h pred after parts.2.2 (List.pairwise_append.mp sorted).2.1)
    | update h before after victim fresh key thread af vl vk fl fk =>
      have parts := ((represents_append h before (victim :: after) none).mp rep).2
      have distinct : fresh.id ≠ victim.id := by intro eq; rw [eq, parts.1] at af; contradiction
      have sorted := (List.pairwise_append.mp physical).2.1
      have same : fresh.key = victim.key := fk.trans vk.symm
      have initialized := heapOrder_write h fresh.id (encode fresh (first after)) closed ordered
        (by intro old ho; rw [af] at ho; contradiction)
        (by simpa only [encode, same] using ordered_tail_target h victim after parts.2 sorted)
      have initClosed := closed_write h fresh.id (encode fresh (first after)) closed
        (represented_first_allocated h after parts.2)
      have victimOld : write h fresh.id (encode fresh (first after)) victim.id =
          some (encode victim (first after)) := by simp [write, distinct.symm, parts.1]
      exact heapOrder_write _ victim.id (encode { victim with tag := .updated } (some fresh.id))
        initClosed initialized
        (by intro old ho; have eq := Option.some.inj (ho.symm.trans victimOld); subst old; rfl)
        (by intro target next ptr hn
            have id : fresh.id = target := Option.some.inj ptr
            rw [← id] at hn
            simp [write] at hn
            subst next
            simp [encode, same])
    | failed h chain a spurious allocated failure =>
      simpa only [failed_cas_preserves_heap h a spurious failure] using ordered

theorem initial_heapOrder : HeapOrder initial.heap := by
  intro id r target next hr edge _
  by_cases eq : id = 0
  · simp [initial, write, eq] at hr
    subst r
    simp [encode] at edge
  · simp [initial, write, eq] at hr

theorem physicalExecution_heapOrder {events s last} (run : PhysicalExecution events s last)
    (rep : Represents s.heap s.chain none) (closed : Closed s.heap)
    (ordered : HeapOrder s.heap) (physical : PhysicalOrder s.chain) : HeapOrder last.heap := by
  induction run with
  | done => exact ordered
  | next step rest ih =>
    have st := physicalStep_forget step
    exact ih (step_represents st rep) (step_closed st rep closed)
      (step_heapOrder step rep closed ordered physical) (step_physical step physical)

theorem reachable_key_monotone {h start target r t}
    (ordered : HeapOrder h) (closed : Closed h)
    (path : Reachable h (some start) target) (hr : h start = some r) (ht : h target = some t) :
    rankKey r.key ≤ rankKey t.key := by
  generalize startEq : some start = ptr at path
  induction path generalizing start r with
  | here id =>
    have eq : start = id := Option.some.inj startEq
    subst start
    have records := Option.some.inj (hr.symm.trans ht)
    simp [records]
  | @next id target record source tail ih =>
    have eq : start = id := Option.some.inj startEq
    subst start
    have records := Option.some.inj (hr.symm.trans source)
    subst r
    cases ptrEq : record.next.ptr with
    | none => rw [ptrEq] at tail; cases tail
    | some succ =>
      obtain ⟨next, hn⟩ := closed id record source succ ptrEq
      have firstBound := ordered id record succ next source ptrEq hn
      have restBound := ih hn ht ptrEq.symm
      omega

/-- The strict-greater early return is safe even for a frozen, detached saved
predecessor. Equal keys do not satisfy this theorem: identity still matters. -/
theorem greater_after_saved_edge_unreachable {events s last pred victim pr vr now successor sr}
    (run : PhysicalExecution events s last) (inv : Invariant s) (closed : Closed s.heap)
    (ordered : HeapOrder s.heap) (physical : PhysicalOrder s.chain)
    (distinct : pred ≠ victim) (predObserved : s.heap pred = some pr)
    (edge : pr.next.ptr = some victim) (victimObserved : s.heap victim = some vr)
    (predNow : last.heap pred = some now) (nextNow : now.next.ptr = some successor)
    (successorNow : last.heap successor = some sr)
    (greater : rankKey vr.key < rankKey sr.key) :
    ¬Reachable last.heap (first last.chain) victim := by
  intro rootPath
  have execution := physicalExecution_forget run
  have lastRep := (execution_refines execution inv).1.1
  have retained := (reachable_iff_mem _ _ _ lastRep).mp rootPath
  have oldPath : Reachable s.heap (some pred) victim :=
    .next predObserved (edge ▸ Reachable.here victim)
  have preserved := execution_paths_to_retained execution inv.1 victimObserved retained oldPath
  obtain ⟨victimNow, hv, sameKey, _⟩ := execution_preserves execution inv.1 victim vr victimObserved
  cases preserved with
  | here => exact distinct rfl
  | next hr tail =>
    have eq := Option.some.inj (hr.symm.trans predNow)
    subst eq
    rw [nextNow] at tail
    have bound := reachable_key_monotone
      (physicalExecution_heapOrder run inv.1 closed ordered physical)
      (execution_closed execution inv.1 closed) tail successorNow hv
    rw [sameKey] at bound
    omega

end Starfish.SortedList.CAS
