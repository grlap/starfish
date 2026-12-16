import Starfish.SkipListSearch
import Starfish.SkipListSweep
import Starfish.SkipListMapCAS

/-!
# Composition with search, map edits and tower ownership

The immutable identity directory names newly allocated carriers. Map
operations can change the base of a building or partially deleted tower.
The cache obtained by a search remains usable across arbitrary delay.
-/

namespace Starfish.SkipList
open Starfish.SortedList.CAS
open Routing (Directory)

/-- A structural miss at level zero is a map miss for every valuation.
A matching candidate supplies exactly the starting fact for miss_witness.
A clean MapEntry carrier can already be a tombstone. -/
theorem find_candidate {d height k thread history ls curr ps}
    (search : Search.Run d height k thread history ls (.done curr ps))
    (head : d 0 = none) (positive : 0 < height) :
    Routing.Cache d k ps ∧
    ((Search.Boundary d k curr ∧ ∃ snap ∈ history, ∀ slots,
      Map.view ⟨snap 0, slots⟩ k = none) ∨
     (∃ id, curr = some id ∧ d id = some k ∧ ∃ snap ∈ history, ∀ b slots,
      Map.Tracks b ⟨snap 0, slots⟩ k id)) := by
  obtain ⟨cache, result⟩ := Search.search_result search head
  refine ⟨cache, ?_⟩
  rcases result with ⟨boundary, snap, mem, absent⟩ | ⟨id, ptr, key, snap, mem, r, hr, live, rk⟩
  · refine .inl ⟨boundary, snap, mem, fun _ => Map.lookup_absent ?_⟩
    intro found
    obtain ⟨c, hc, ck, _⟩ := visible_origin _ _ found
    have valid := (Search.run_safe search head).2.1 snap mem 0 positive
    exact absent c.id ((Routing.chain_key valid hc).symm.trans ck)
      (List.mem_map.mpr ⟨c, hc, rfl⟩)
  · refine .inr ⟨id, ptr, key, snap, mem, fun _ _ => .clean (next := r.next.ptr) ?_⟩
    change (snap 0).heap id = _
    rw [hr, ← rk, ← live]

/-- Only fresh identities need a directory entry supplied by the allocator. -/
def NamesNew (d : Directory) (s t : State) : Prop :=
  ∀ c ∈ t.chain, s.heap c.id = none → c.key = d c.id

theorem physical_routing {d thread e s t} (step : PhysicalStep thread e s t)
    (named : NamesNew d s t) : ∃ label, Routing.Move d label s t := by
  cases step with
  | insert h xs ys p f k thread fresh pl fl fk below above lo hi =>
    exact ⟨_, .publish h xs ys p f fresh pl fl (named f (by simp) fresh) lo hi⟩
  | other step noInsert =>
    cases step with
    | insert => exact False.elim (noInsert _ rfl)
    | mark h xs ys v k thread vl vk => exact ⟨_, .mark h xs ys v k vl vk⟩
    | unlink h xs ys p v thread pl vm => exact ⟨_, .snip h xs ys p v pl vm⟩
    | update h xs ys v f k thread fresh vl vk fl fk =>
      exact ⟨_, .splice h xs ys v f k fresh vl vk fl fk (named f (by simp) fresh)⟩
    | failed h chain a spurious _ failure =>
      simp only [failed_cas_preserves_heap h a spurious failure]
      exact ⟨_, .idle _⟩

theorem map_routing {d b e s t} (move : Map.Move b e s t)
    (valid : Map.Valid b s) (named : NamesNew d s.nodes t.nodes) :
    ∃ label, Routing.Move d label s.nodes t.nodes := by
  rcases Map.structural move valid.sorted with eq | ⟨_, step⟩
  · rw [eq]; exact ⟨_, .idle _⟩
  · exact physical_routing step named

/-- The original search can be arbitrarily old. A matching full word
and a directory shared with the current base are enough to publish. -/
theorem searched_insert {d height k reader history ls curr pred rest b s r v thread}
    (search : Search.Run d height k reader history ls (.done curr (some pred :: rest)))
    (head : d 0 = none) (different : ∀ j, curr = some j → d j ≠ some k)
    (valid : Map.Valid b s) (named : Routing.Keys d s.nodes.heap)
    (current : s.nodes.heap pred = some r) (matched : r.next = ⟨curr, .live⟩)
    (f : Cell) (fresh : s.nodes.heap f.id = none) (live : f.tag = .live) (key : f.key = some k) :
    ∃ t, Map.Move b (.edit k none (some v)) s t ∧
      execute (write s.nodes.heap f.id (encode f curr))
        ⟨thread, pred, ⟨curr, .live⟩, ⟨some f.id, .live⟩⟩ = (t.nodes.heap, .success) := by
  obtain ⟨cache, result⟩ := Search.search_result search head
  rcases result with ⟨boundary, _⟩ | ⟨id, ptr, same, _⟩
  · refine Map.publish_cas valid current matched ?_ ?_ f fresh live key
    · rw [named _ _ current]
      exact cache pred (by simp)
    · intro j next ptr read
      rw [named _ _ read]
      exact boundary j ptr
  · exact False.elim (different id ptr same)

/-- insert_at_level may publish just before another routing slot with the
same key. Non-strict suffix ordering follows from a single local comparison. -/
theorem upper_publish {d s p r k thread} (valid : Routing.Valid d s)
    (lower : Routing.Below d k p) (read : s.heap p = some r) (clean : r.next.tag = .live)
    (stop : ∀ j, r.next.ptr = some j → k + 1 ≤ rankKey (d j))
    (f : Cell) (fresh : s.heap f.id = none) (live : f.tag = .live)
    (key : f.key = some k) (named : d f.id = some k) :
    ∃ t, Routing.Move d (some f.id) s t ∧
      execute (write s.heap f.id (encode f r.next.ptr))
        ⟨thread, p, r.next, ⟨some f.id, .live⟩⟩ = (t.heap, .success) := by
  obtain ⟨xs, c, ys, chain, cid, cl, ck, tail⟩ :=
    matching_window s p _ r valid.represented valid.live read rfl clean
  have rep : Represents s.heap (xs ++ c :: ys) none := chain ▸ valid.represented
  have rk : rank f = k + 1 := by simp [rank, key, rankKey]
  have lo : rank c ≤ rank f := by
    rw [rk, rank, ck, valid.keys _ _ read]
    exact Nat.le_of_lt lower
  have hi : ∀ x ∈ ys, rank f ≤ rank x := by
    intro x mem
    cases ys with
    | nil => contradiction
    | cons a rest =>
      have firstBound := stop a.id tail.symm
      rw [← Routing.chain_key valid (c := a) (by rw [chain]; simp)] at firstBound
      rw [rk]
      rcases List.mem_cons.mp mem with eq | later
      · subst x; exact firstBound
      have sorted : PhysicalOrder (xs ++ c :: a :: rest) := chain ▸ valid.sorted
      exact Nat.le_trans firstBound ((List.pairwise_cons.mp
        (List.pairwise_cons.mp (List.pairwise_append.mp sorted).2.1).2).1 x later)
  let t : State := ⟨insertHeap s.heap c f ys, xs ++ c :: f :: ys⟩
  have ne := represents_fresh _ _ rep f.id fresh c (by simp)
  refine ⟨t, ?_, ?_⟩
  · simpa only [← chain] using Routing.Move.publish (directory := d) s.heap xs ys c f fresh cl
      live (key.trans named.symm) lo hi
  · have eq : r.next = ⟨first ys, .live⟩ := by rw [tail, ← clean]
    simpa only [cid, eq] using insert_is_cas s.heap xs ys c f thread rep cl ne.symm

namespace Projection

theorem build_base {d height id ls sig} (build : Build d height id ls sig) :
    0 < height ∧ ∃ r, (ls 0).heap id = some r := by
  induction build with
  | start positive _ _ read _ _ => exact ⟨positive, _, read⟩
  | @edit ls sig l label t prev inside move _ builder noUpper ih =>
    obtain ⟨positive, r, read⟩ := ih
    refine ⟨positive, ?_⟩
    by_cases eq : l = 0
    · subst l
      obtain ⟨_, _, ok, _⟩ := build_projects prev
      obtain ⟨v, now, _⟩ := Routing.move_preserves move (ok.valid 0 inside).represented id r read
      exact ⟨v, by simpa [replaceLevel] using now⟩
    · exact ⟨r, by simpa [replaceLevel, Ne.symm eq] using read⟩
  | complete _ _ ih | signal _ _ _ _ _ ih => exact ih

inductive History (d : Directory) (b : Map.Backend) :
    Map.Snapshot → List Map.Change → Map.Snapshot → Prop where
  | done (s) : History d b s [] s
  | next {s t u e es} (move : Map.Move b e s t) (named : NamesNew d s.nodes t.nodes)
      (rest : History d b t es u) : History d b s (e :: es) u

/-- Every admitted mutation history on the base projects into the same
tower construction and also has the sequential value semantics. -/
theorem map_history {d b s es t height id ls sig}
    (history : History d b s es t) (valid : Map.Valid b s)
    (build : Build d height id ls sig) (base : ls 0 = s.nodes) :
    Map.Sequential (Map.view s) es (Map.view t) ∧
    Build d height id (replaceLevel ls 0 t.nodes) sig := by
  induction history generalizing ls with
  | done s =>
    have same : replaceLevel ls 0 s.nodes = ls := by
      funext l
      by_cases eq : l = 0 <;> simp [replaceLevel, eq, base]
    exact ⟨.done _, by rwa [same]⟩
  | @next s t u e es move named rest ih =>
    obtain ⟨label, edit⟩ := map_routing move valid named
    obtain ⟨pos, r, read⟩ := build_base build
    obtain ⟨_, _, ok, _⟩ := build_projects build
    rw [← base] at edit
    have permit : PublishOK sig id 0 label := by
      intro fresh
      subst label
      rw [(new_slot edit (ok.valid 0 pos)).1] at read
      contradiction
    have next := Build.edit build pos edit (base_order _ _) permit (by simp)
    obtain ⟨seq, rebuilt⟩ := ih (Map.move_valid move valid) next (by simp [replaceLevel])
    refine ⟨.next (Map.move_refines move valid) seq, ?_⟩
    have eq : replaceLevel (replaceLevel ls 0 t.nodes) 0 u.nodes = replaceLevel ls 0 u.nodes := by
      funext l
      by_cases h : l = 0 <;> simp [replaceLevel, h]
    rwa [eq] at rebuilt

/-- The cached predecessors can come from a search in a different
snapshot and at a different height. Only their immutable key bounds cross
that interval. Cleanup may run in either of the two winning branches. -/
theorem searched_delete {d maxHeight height k reader history searchEnd curr preds
    id thread sig ls last}
    (search : Search.Run d maxHeight k reader history searchEnd (.done curr preds))
    (build : Build d height id ls sig)
    (completed : sig.finished = true) (notified : sig.notified = true)
    (head : d 0 = none) (name : d id = some k)
    (sweep : Sweep d height id k thread sig preds height ls last) :
    ¬TowerReachable last height id ∧
    ∃ retired, TowerRun height {} retired ∧ Match d height id last retired ∧
      retired.retirements = 1 ∧ retired.tickets = [] :=
  physical_delete build completed notified head name (Search.search_result search head).1 sweep

end Projection
end Starfish.SkipList
