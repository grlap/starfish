import Starfish.SortedListReachability

/-!
# Search coverage under continuous key presence

An unsuccessful search need not describe the state at its return: another
thread may insert after it passed the relevant position. The right obligation
is historical. This layer tracks a path to a live representative while a key
stays continuously present, including identity replacement by UPDATE.
-/

namespace Starfish.SortedList.CAS

def KeyPath (h : Heap) (start : Option Nat) (key : Nat) : Prop :=
  ∃ target r, h target = some r ∧ r.key = some key ∧ r.next.tag = .live ∧
    Reachable h start target

theorem root_keyPath (s : State) (key : Nat) (rep : Represents s.heap s.chain none)
    (present : key ∈ visible s.chain) : KeyPath s.heap (first s.chain) key := by
  obtain ⟨c, hc, ck, ct⟩ := visible_origin s.chain key present
  obtain ⟨before, after, chain⟩ := List.append_of_mem hc
  have hr := ((represents_append s.heap before (c :: after) none).mp (chain ▸ rep)).2.1
  exact ⟨c.id, encode c (first after), hr, ck, ct,
    (reachable_iff_mem _ _ _ rep).mpr (List.mem_map.mpr ⟨c, hc, rfl⟩)⟩

theorem keyPath_tail {h id r key} (hr : h id = some r)
    (skip : r.key ≠ some key ∨ r.next.tag ≠ .live)
    (path : KeyPath h (some id) key) : KeyPath h r.next.ptr key := by
  obtain ⟨target, record, ht, hk, live, path⟩ := path
  refine ⟨target, record, ht, hk, live, ?_⟩
  cases path with
  | here =>
    have eq := Option.some.inj (hr.symm.trans ht)
    subst record
    rcases skip with noKey | noLive
    · exact False.elim (noKey hk)
    · exact False.elim (noLive live)
  | next hsource tail =>
    have eq := Option.some.inj (hsource.symm.trans hr)
    subst eq
    exact tail

theorem keep_live_keyPath {thread event s next start key target r'}
    (step : Step thread event s next) (rep : Represents s.heap s.chain none)
    (live : LiveComplete s) (path : Reachable s.heap start target)
    (newRecord : next.heap target = some r') (newKey : r'.key = some key)
    (newLive : r'.next.tag = .live) : KeyPath next.heap start key := by
  obtain ⟨c, hc, cid⟩ := step_liveComplete step rep live target r' newRecord newLive
  exact ⟨target, r', newRecord, newKey, newLive,
    step_paths_to_retained step rep (List.mem_map.mpr ⟨c, hc, cid⟩) path⟩

/-- A mutation can destroy a live-key path only by making the key absent.
UPDATE transfers the path to its fresh representative without a membership gap. -/
theorem step_keyPath {thread event s next start key}
    (step : Step thread event s next) (inv : Invariant s) (live : LiveComplete s)
    (path : KeyPath s.heap start key) :
    key ∉ visible next.chain ∨ KeyPath next.heap start key := by
  obtain ⟨target, r, hr, hk, rl, path⟩ := path
  cases step with
  | insert h before after pred fresh inserted thread af pl fl fk b a =>
    have st := Step.insert h before after pred fresh inserted thread af pl fl fk b a
    have nf : target ≠ fresh.id := by intro eq; simp_all
    apply Or.inr
    by_cases ep : target = pred.id
    · subst target
      have old := ((represents_append h before (pred :: after) none).mp inv.1).2.1
      have eq := Option.some.inj (hr.symm.trans old)
      subst r
      exact keep_live_keyPath st inv.1 live path
        (show insertHeap h pred fresh after pred.id = some (encode pred (some fresh.id)) by simp [insertHeap, write])
        hk pl
    · exact keep_live_keyPath st inv.1 live path
        (show insertHeap h pred fresh after target = some r by simpa [insertHeap, write, ep, nf] using hr) hk rl
  | mark h before after victim erased thread vl vk =>
    have st := Step.mark h before after victim erased thread vl vk
    by_cases ev : target = victim.id
    · subst target
      have old := ((represents_append h before (victim :: after) none).mp inv.1).2.1
      have eq := Option.some.inj (hr.symm.trans old)
      subst r
      have keys : key = erased := Option.some.inj (hk.symm.trans vk)
      subst key
      apply Or.inl
      rw [mark_visible before after victim erased vl vk inv.2]
      simp [mem_erase]
    · exact Or.inr (keep_live_keyPath st inv.1 live path
        (show markHeap h victim after target = some r by simpa [markHeap, write, ev] using hr) hk rl)
  | unlink h before after pred victim thread pl vm =>
    have st := Step.unlink h before after pred victim thread pl vm
    apply Or.inr
    by_cases ep : target = pred.id
    · subst target
      have old := ((represents_append h before (pred :: victim :: after) none).mp inv.1).2.1
      have eq := Option.some.inj (hr.symm.trans old)
      subst r
      exact keep_live_keyPath st inv.1 live path
        (show unlinkHeap h pred after pred.id = some (encode pred (first after)) by simp [unlinkHeap, write]) hk pl
    · exact keep_live_keyPath st inv.1 live path
        (show unlinkHeap h pred after target = some r by simpa [unlinkHeap, write, ep] using hr) hk rl
  | update h before after victim fresh replaced thread af vl vk fl fk =>
    have st := Step.update h before after victim fresh replaced thread af vl vk fl fk
    have nf : target ≠ fresh.id := by intro eq; simp_all
    apply Or.inr
    by_cases ev : target = victim.id
    · subst target
      have old := ((represents_append h before (victim :: after) none).mp inv.1).2.1
      have eq := Option.some.inj (hr.symm.trans old)
      subst r
      have distinct := represents_fresh h _ inv.1 fresh.id af victim (by simp)
      have oldPath := update_paths h victim fresh after af distinct.symm old path
      refine ⟨fresh.id, encode fresh (first after), by simp [updateHeap, write, distinct.symm],
        fk.trans (vk.symm.trans hk), fl, ?_⟩
      apply reachable_trans oldPath
      exact .next (r := encode { victim with tag := .updated } (some fresh.id))
        (by simp [updateHeap, write]) (.here fresh.id)
    · exact keep_live_keyPath st inv.1 live path
        (show updateHeap h victim fresh after target = some r by simpa [updateHeap, write, ev, nf] using hr) hk rl
  | failed h chain a spurious allocated failure =>
    apply Or.inr
    simpa only [failed_cas_preserves_heap h a spurious failure] using
      (show KeyPath h start key from ⟨target, r, hr, hk, rl, path⟩)

def SearchCoverage (h : Heap) (key : Nat) : SearchPC → Prop
  | .start => True
  | .inspect _ curr => KeyPath h curr key
  | .recheck _ curr => KeyPath h (some curr) key
  | .help _ curr _ => KeyPath h (some curr) key
  | .found _ curr => KeyPath h curr key
  | .fault => False

theorem coverage_interference {thread event s next key pc}
    (step : Step thread event s next) (inv : Invariant s) (live : LiveComplete s)
    (present : key ∈ visible next.chain) (covered : SearchCoverage s.heap key pc) :
    SearchCoverage next.heap key pc := by
  cases pc with
  | start => trivial
  | fault => exact covered
  | inspect | recheck | help | found =>
    exact (step_keyPath step inv live covered).resolve_left (fun absent => absent present)

theorem coverage_tick {s next key thread pc pc'}
    (machine : searchTick s.heap key thread pc = (next.heap, pc'))
    (simulation : next = s ∨ PhysicalStep thread .silent s next)
    (safe : SafeSearch s key pc) (present : key ∈ visible s.chain)
    (nextPresent : key ∈ visible next.chain) (covered : SearchCoverage s.heap key pc) :
    SearchCoverage next.heap key pc' := by
  have carry : ∀ ptr, KeyPath s.heap ptr key → KeyPath next.heap ptr key := by
    intro ptr path
    rcases simulation with eq | st
    · simpa only [eq] using path
    · exact (step_keyPath (physicalStep_forget st) safe.1 safe.2.1 path).resolve_left
        (fun absent => absent nextPresent)
  have npc : (searchTick s.heap key thread pc).2 = pc' := congrArg Prod.snd machine
  rw [← npc]
  cases pc with
  | start =>
    cases hc : s.chain with
    | nil =>
      have head := safe.2.2.2.1
      simp [hc, HasSentinel] at head
    | cons c cs =>
      have head : c.id = 0 ∧ c.key = none ∧ c.tag = .live := by
        simpa [hc, HasSentinel] using safe.2.2.2.1
      have rep := safe.1.1
      rw [hc] at rep
      have hr : s.heap 0 = some (encode c (first cs)) := by simpa only [head.1] using rep.1
      have path := root_keyPath s key safe.1.1 present
      have root : first s.chain = some 0 := by simp [hc, first, head.1]
      rw [root] at path
      simp only [searchTick, hr, SearchCoverage]
      exact carry _ (keyPath_tail hr (Or.inl (by simp [encode, head.2.1])) path)
  | inspect pred curr =>
    cases curr with
    | none => exact carry none covered
    | some curr =>
      obtain ⟨r, hr⟩ := safe.2.2.2.2.2.2 curr rfl
      simp only [searchTick, hr]
      split
      · exact carry (some curr) covered
      · cases hk : r.key with
        | none => exact carry _ (keyPath_tail hr (Or.inl (by simp [hk])) covered)
        | some k =>
          dsimp only
          by_cases upper : key ≤ k
          · simp only [if_pos upper, SearchCoverage]
            exact carry (some curr) covered
          · simp only [if_neg upper, SearchCoverage]
            apply carry _ (keyPath_tail hr (Or.inl _) covered)
            intro eq
            have same : k = key := Option.some.inj (hk.symm.trans eq)
            omega
  | recheck pred curr =>
    obtain ⟨r, k, hr, _, _⟩ := safe.2.2.2.2.2.2
    simp only [searchTick, hr]
    split
    · trivial
    · exact carry (some curr) covered
  | help pred curr saved =>
    obtain ⟨r, hr, word, marked⟩ := safe.2.2.2.2.2.2
    simp only [searchTick]
    split
    · have path := keyPath_tail hr (Or.inr (by simpa only [word] using marked)) covered
      exact carry saved.ptr (word ▸ path)
    · trivial
  | found pred curr => exact carry curr covered
  | fault => exact covered

theorem search_move_coverage {s next key thread pc pc'}
    (move : SearchMove key thread s pc next pc') (safe : SafeSearch s key pc)
    (present : key ∈ visible s.chain) (nextPresent : key ∈ visible next.chain)
    (covered : SearchCoverage s.heap key pc) : SearchCoverage next.heap key pc' := by
  cases move with
  | tick machine simulation => exact coverage_tick machine simulation safe present nextPresent covered
  | interference step => exact coverage_interference (physicalStep_forget step) safe.1 safe.2.1 nextPresent covered

/-- A finite execution with its actual observation states retained for the
historical lookup specification. This does not constrain key membership. -/
inductive ObservedSearch (key thread : Nat) : List State → State → SearchPC → State → SearchPC → Prop where
  | done (s pc) : ObservedSearch key thread [s] s pc s pc
  | next {s mid last pc pc' pc'' states} (move : SearchMove key thread s pc mid pc')
      (rest : ObservedSearch key thread states mid pc' last pc'') :
      ObservedSearch key thread (s :: states) s pc last pc''

theorem observedSearch_forget {states s last key thread pc pc'}
    (run : ObservedSearch key thread states s pc last pc') : SearchRun key thread s pc last pc' := by
  induction run with
  | done => exact .done _ _
  | next move rest ih => exact .next move ih

theorem searchRun_observe {s last key thread pc pc'}
    (run : SearchRun key thread s pc last pc') :
    ∃ states, ObservedSearch key thread states s pc last pc' := by
  induction run with
  | done => exact ⟨[_], .done _ _⟩
  | next move rest ih =>
    obtain ⟨states, observed⟩ := ih
    exact ⟨_ :: states, .next move observed⟩

theorem searchRun_append {s mid last key thread pc pc' pc''}
    (left : SearchRun key thread s pc mid pc') (right : SearchRun key thread mid pc' last pc'') :
    SearchRun key thread s pc last pc'' := by
  induction left with
  | done => exact right
  | next move rest ih => exact .next move (ih right)

theorem observedSearch_first {states s last key thread pc pc'}
    (run : ObservedSearch key thread states s pc last pc') : s ∈ states := by
  cases run <;> simp

theorem observedSearch_coverage {states s last key thread pc pc'}
    (run : ObservedSearch key thread states s pc last pc') (safe : SafeSearch s key pc)
    (alwaysPresent : ∀ state ∈ states, key ∈ visible state.chain)
    (covered : SearchCoverage s.heap key pc) : SearchCoverage last.heap key pc' := by
  induction run with
  | done => exact covered
  | next move rest ih =>
    have nextPresent := alwaysPresent _ (List.mem_cons_of_mem _ (observedSearch_first rest))
    exact ih (search_move_safe move safe) (fun state hm => alwaysPresent state (by simp [hm]))
      (search_move_coverage move safe (alwaysPresent _ (by simp)) nextPresent covered)

theorem observedSearch_heapOrder {states s last key thread pc pc'}
    (run : ObservedSearch key thread states s pc last pc') (safe : SafeSearch s key pc)
    (ordered : HeapOrder s.heap) : HeapOrder last.heap := by
  induction run with
  | done => exact ordered
  | next move rest ih =>
    apply ih (search_move_safe move safe)
    cases move with
    | interference step => exact step_heapOrder step safe.1.1 safe.2.2.1 ordered safe.2.2.2.2.1
    | tick machine simulation =>
      rcases simulation with eq | step
      · simpa only [eq] using ordered
      · exact step_heapOrder step safe.1.1 safe.2.2.1 ordered safe.2.2.2.2.1

def Miss (h : Heap) (key : Nat) (curr : Option Nat) : Prop :=
  curr = none ∨ ∃ id r k, curr = some id ∧ h id = some r ∧ r.key = some k ∧ key < k

/-- A negative head-rooted lookup has an absence witness *during its own
execution*, not necessarily at return. UPDATE without a membership gap cannot
make this search falsely miss a continuously present key. -/
theorem search_absence_witness {states s last key thread pred curr}
    (run : ObservedSearch key thread states s .start last (.found pred curr))
    (safe : SafeSearch s key .start) (ordered : HeapOrder s.heap)
    (miss : Miss last.heap key curr) : ∃ state ∈ states, key ∉ visible state.chain := by
  classical
  by_cases witness : ∃ state ∈ states, key ∉ visible state.chain
  · exact witness
  · have present : ∀ state ∈ states, key ∈ visible state.chain := by
      intro state hm
      by_cases hp : key ∈ visible state.chain
      · exact hp
      · exact False.elim (witness ⟨state, hm, hp⟩)
    have covered := observedSearch_coverage run safe present trivial
    obtain ⟨target, r, hr, hk, _, path⟩ := covered
    rcases miss with null | ⟨id, record, k, ptr, hd, hkey, greater⟩
    · rw [null] at path
      cases path
    · rw [ptr] at path
      have lastSafe := search_run_safe (observedSearch_forget run) safe
      have bound := reachable_key_monotone (observedSearch_heapOrder run safe ordered)
        lastSafe.2.2.1 path hd hr
      simp only [hk, hkey, rankKey] at bound
      omega

theorem live_record_visible (s : State) (id : Nat) (r : Record) (key : Nat)
    (rep : Represents s.heap s.chain none) (live : LiveComplete s)
    (hr : s.heap id = some r) (hk : r.key = some key) (hl : r.next.tag = .live) :
    key ∈ visible s.chain := by
  obtain ⟨c, hc, cid⟩ := live id r hr hl
  obtain ⟨before, after, chain⟩ := List.append_of_mem hc
  have cr := ((represents_append s.heap before (c :: after) none).mp (chain ▸ rep)).2.1
  rw [cid, hr] at cr
  have eq := Option.some.inj cr
  have ck : c.key = some key := (congrArg Record.key eq).symm.trans hk
  have ct : c.tag = .live := (congrArg (fun r : Record => r.next.tag) eq).symm.trans hl
  simp [chain, visible_append, visible, ck, ct]

def Hit (h : Heap) (key : Nat) (pc : SearchPC) : Prop :=
  ∃ pred curr r, pc = .found pred (some curr) ∧ h curr = some r ∧ r.key = some key

theorem tick_hit_source (s : State) (key thread : Nat) (pc : SearchPC)
    (safe : SafeSearch s key pc)
    (hit : Hit (searchTick s.heap key thread pc).1 key (searchTick s.heap key thread pc).2) :
    key ∈ visible s.chain ∨ Hit s.heap key pc := by
  cases pc with
  | start =>
    simp only [searchTick] at hit
    split at hit <;> simp [Hit] at hit
  | inspect pred curr =>
    cases curr with
    | none => simp [searchTick, Hit] at hit
    | some curr =>
      obtain ⟨r, hr⟩ := safe.2.2.2.2.2.2 curr rfl
      simp only [searchTick, hr] at hit
      split at hit
      · simp [Hit] at hit
      · cases rk : r.key with
        | none => simp [rk, Hit] at hit
        | some k =>
          simp only [rk] at hit
          split at hit <;> simp [Hit] at hit
  | recheck pred curr =>
    obtain ⟨r, k, hr, _, _⟩ := safe.2.2.2.2.2.2
    simp only [searchTick, hr] at hit
    split at hit
    · simp [Hit] at hit
    next unmarked =>
      have hl : r.next.tag = .live := by simpa using unmarked
      obtain ⟨p, c, record, pcEq, recordEq, keyEq⟩ := hit
      have ci : curr = c := Option.some.inj (SearchPC.found.inj pcEq).2
      subst c
      have eq := Option.some.inj (hr.symm.trans recordEq)
      subst record
      exact Or.inl (live_record_visible s curr r key safe.1.1 safe.2.1 hr keyEq hl)
  | help pred curr saved =>
    simp only [searchTick] at hit
    split at hit <;> simp [Hit] at hit
  | found pred curr => exact Or.inr hit
  | fault => exact False.elim safe.2.2.2.2.2

theorem interference_hit_source {s next key pc thread event}
    (step : Step thread event s next) (safe : SafeSearch s key pc)
    (hit : Hit next.heap key pc) : Hit s.heap key pc := by
  obtain ⟨pred, curr, r, pcEq, hr, hk⟩ := hit
  subst pc
  obtain ⟨old, k, ho, _, _⟩ := safe.2.2.2.2.2.2 curr rfl
  obtain ⟨now, hn, sameKey, _⟩ := step_preserves step safe.1.1 curr old ho
  have eq := Option.some.inj (hn.symm.trans hr)
  subst now
  exact ⟨pred, curr, old, rfl, ho, sameKey.symm.trans hk⟩

theorem observedSearch_hit_witness {states s last key thread pc pc'}
    (run : ObservedSearch key thread states s pc last pc') (safe : SafeSearch s key pc)
    (hit : Hit last.heap key pc') :
    (∃ state ∈ states, key ∈ visible state.chain) ∨ Hit s.heap key pc := by
  induction run with
  | done => exact Or.inr hit
  | next move rest ih =>
    rcases ih (search_move_safe move safe) hit with witness | midHit
    · obtain ⟨state, hm, hp⟩ := witness
      exact Or.inl ⟨state, by simp [hm], hp⟩
    · cases move with
      | interference step => exact Or.inr (interference_hit_source (physicalStep_forget step) safe midHit)
      | tick machine simulation =>
        have hp := tick_hit_source _ key thread _ safe (by simpa only [machine] using midHit)
        rcases hp with present | oldHit
        · exact Or.inl ⟨_, by simp, present⟩
        · exact Or.inr oldHit

/-- A positive head-rooted lookup has a presence witness inside its own
execution. Later marking or physical unlinking does not invalidate that witness. -/
theorem search_presence_witness {states s last key thread pred curr r}
    (run : ObservedSearch key thread states s .start last (.found pred (some curr)))
    (safe : SafeSearch s key .start) (record : last.heap curr = some r)
    (keyEq : r.key = some key) : ∃ state ∈ states, key ∈ visible state.chain := by
  rcases observedSearch_hit_witness run safe ⟨pred, curr, r, rfl, record, keyEq⟩ with witness | initialHit
  · exact witness
  · simp [Hit] at initialHit

end Starfish.SortedList.CAS
