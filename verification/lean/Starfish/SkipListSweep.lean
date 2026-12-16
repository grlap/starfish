import Starfish.SkipListConstruction
import Starfish.SkipListUnlinkLoop

/-!
# Descending physical deletion

The source starts each level at a saved smaller-key predecessor or HEAD.
The scan executes unlink_at_level until it returns. Competing heap actions
may intervene on any level. No source transition tests ghost reachability.
-/

namespace Starfish.SkipList.Projection
open Starfish.SortedList.CAS
open Routing (Directory Cache UnlinkPC UnlinkStep UnlinkSafe)

def Preserved (height id : Nat) (ls ts : Levels) : Prop :=
  ∀ j < height, id ∉ (ls j).chain.map Cell.id → id ∉ (ts j).chain.map Cell.id

theorem preserved_trans {height id ls ms ts}
    (left : Preserved height id ls ms) (right : Preserved height id ms ts) :
    Preserved height id ls ts := fun l inside absent => right l inside (left l inside absent)

theorem preserved_move {d height id sig actor ls w l label t}
    (ok : Owned d height id sig actor ls w)
    (move : Routing.Move d label (ls l) t) (builder : PublishOK sig id l label) :
    Preserved height id ls (replaceLevel ls l t) := by
  intro j _ absent kept
  by_cases eq : j = l
  · subst j
    exact absent (Routing.move_no_resurrection move (owner_quiet ok builder)
      (by simpa [replaceLevel] using kept))
  · exact absent (by simpa [replaceLevel, eq] using kept)

/-- A missing upper slot was never published. No dereference of a private
slot by a different thread is modeled. The base mark precedes notification. -/
def Marked (s : State) (id : Nat) := ∀ r, s.heap id = some r → r.next.tag ≠ .live

theorem stays_marked {d s t id label} (valid : Routing.Valid d s)
    (move : Routing.Move d label s t) (quiet : label ≠ some id) (marked : Marked s id) :
    Marked t id := by
  intro v read
  cases old : s.heap id with
  | none => rw [remains_missing move quiet valid old] at read; contradiction
  | some r =>
    obtain ⟨_, now, _, frozen⟩ := Routing.move_preserves move valid.represented id r old
    rw [frozen (marked r old), read] at now
    cases now
    exact marked _ old

/-- An upper-level mark is either already established (including an
unpublished slot), or a matching live word yields the required mark CAS.
A failed weak attempt can retry after an arbitrary intervening edit. -/
theorem mark_enabled {d s id k} (valid : Routing.Valid d s) (name : d id = some k)
    (thread : Nat) :
    Marked s id ∨ ∃ r t, s.heap id = some r ∧ r.next.tag = .live ∧
      Routing.Move d none s t ∧ Marked t id ∧
      execute s.heap ⟨thread, id, r.next, ⟨r.next.ptr, .deleted⟩⟩ = (t.heap, .success) := by
  cases read : s.heap id with
  | none => exact .inl (by simp [Marked, read])
  | some r =>
    by_cases live : r.next.tag = .live
    · obtain ⟨xs, c, ys, chain, cid, cl, ck, tail⟩ :=
        matching_window s id _ r valid.represented valid.live read rfl live
      have key := ck.trans ((valid.keys _ _ read).trans name)
      let t : State := ⟨markHeap s.heap c ys, xs ++ { c with tag := .deleted } :: ys⟩
      refine .inr ⟨r, t, rfl, live, ?_, ?_, ?_⟩
      · simpa only [← chain] using Routing.Move.mark (directory := d) s.heap xs ys c k cl key
      · simp [Marked, t, markHeap, write, cid, encode]
      · have word : r.next = ⟨first ys, .live⟩ := by rw [tail, ← live]
        have rep : Represents s.heap (xs ++ c :: ys) none := chain ▸ valid.represented
        simpa only [cid, word] using mark_is_cas s.heap xs ys c thread rep cl
    · exact .inl (by simp [Marked, read, live])

inductive Walk (d : Directory) (height id k thread : Nat) (sig : Handshake)
    (l : Nat) (cache : List (Option Nat)) : Levels → UnlinkPC → Levels → Prop where
  | returned {ls reason} : Walk d height id k thread sig l cache ls (.done reason) ls
  | localStep {ls : Levels} {pc label next pc' last}
      (step : UnlinkStep d id k thread cache (ls l) pc label next pc')
      (order : BottomUp ls l label)
      (builder : PublishOK sig id l label)
      (rest : Walk d height id k thread sig l cache (replaceLevel ls l next) pc' last) :
      Walk d height id k thread sig l cache ls pc last
  | other {ls : Levels} {pc j label next last} (inside : j < height) (different : l ≠ j)
      (move : Routing.Move d label (ls j) next) (order : BottomUp ls j label)
      (builder : PublishOK sig id j label)
      (rest : Walk d height id k thread sig l cache (replaceLevel ls j next) pc last) :
      Walk d height id k thread sig l cache ls pc last

theorem walk_projects {d height id k thread sig l cache ls pc last actor w}
    (walk : Walk d height id k thread sig l cache ls pc last)
    (head : d 0 = none) (name : d id = some k) (inside : l < height)
    (cached : Cache d k cache) (ok : Owned d height id sig actor ls w)
    (marked : Marked (ls l) id) (safe : UnlinkSafe d id k (ls l) pc) :
    ∃ u, TowerRun height w u ∧ Owned d height id sig actor last u ∧
      Preserved height id ls last ∧ id ∉ (last l).chain.map Cell.id := by
  induction walk generalizing w with
  | returned => exact ⟨w, .done _, ok, fun _ _ h => h, safe⟩
  | localStep step order builder rest ih =>
    have move := Routing.unlink_move step
    obtain ⟨u, event, next⟩ := owner_move ok inside move order builder
    have localSafe := Routing.unlink_safe step head name cached (owner_quiet ok builder)
      (ok.valid l inside) marked safe
    have dead := stays_marked (ok.valid l inside) move (owner_quiet ok builder) marked
    obtain ⟨v, trail, final, kept, absent⟩ := ih next (by simpa [replaceLevel] using dead)
      (by simpa [replaceLevel] using localSafe)
    exact ⟨v, .next event trail, final, preserved_trans (preserved_move ok move builder) kept, absent⟩
  | other bounds ne move order builder rest ih =>
    obtain ⟨u, event, next⟩ := owner_move ok bounds move order builder
    obtain ⟨v, trail, final, kept, absent⟩ := ih next (by simpa [replaceLevel, ne] using marked)
      (by simpa [replaceLevel, ne] using safe)
    exact ⟨v, .next event trail, final, preserved_trans (preserved_move ok move builder) kept, absent⟩

/-- The remaining counter includes level zero. The predecessor at index l
defaults to HEAD for a truncated cache, as in physical_delete. -/
inductive Sweep (d : Directory) (height id k thread : Nat) (sig : Handshake)
    (preds : List (Option Nat)) : Nat → Levels → Levels → Prop where
  | finished {ls} : Sweep d height id k thread sig preds 0 ls ls
  | edit {ls : Levels} {remaining l label next last} (inside : l < height)
      (move : Routing.Move d label (ls l) next) (order : BottomUp ls l label)
      (builder : PublishOK sig id l label)
      (rest : Sweep d height id k thread sig preds remaining (replaceLevel ls l next) last) :
      Sweep d height id k thread sig preds remaining ls last
  | scan {ls : Levels} {l mid last} (markedUpper : 0 < l → Marked (ls l) id)
      (walk : Walk d height id k thread sig l (preds.drop (l + 1)) ls
        (.load ((preds[l]?.join).getD 0)) mid)
      (rest : Sweep d height id k thread sig preds l mid last) :
      Sweep d height id k thread sig preds (l + 1) ls last

theorem initial_below {d k preds} (head : d 0 = none) (cached : Cache d k preds) (l : Nat) :
    Routing.Below d k ((preds[l]?.join).getD 0) := by
  have root : Routing.Below d k 0 := by simp [Routing.Below, rankKey, head]
  cases read : preds[l]? with
  | none => exact root
  | some ptr =>
    cases ptr with
    | none => exact root
    | some p => exact cached p (List.mem_of_getElem? read)

theorem sweep_projects {d height id k thread sig preds remaining ls last actor w}
    (sweep : Sweep d height id k thread sig preds remaining ls last)
    (head : d 0 = none) (name : d id = some k) (cached : Cache d k preds)
    (ok : Owned d height id sig actor ls w) (bounds : remaining ≤ height) :
    ∃ u, TowerRun height w u ∧ Owned d height id sig actor last u ∧ Preserved height id ls last ∧
      ∀ l < remaining, id ∉ (last l).chain.map Cell.id := by
  induction sweep generalizing w with
  | finished => exact ⟨w, .done _, ok, fun _ _ h => h, by simp⟩
  | edit inside move order builder rest ih =>
    obtain ⟨u, event, next⟩ := owner_move ok inside move order builder
    obtain ⟨v, trail, final, kept, absent⟩ := ih next bounds
    exact ⟨v, .next event trail, final, preserved_trans (preserved_move ok move builder) kept, absent⟩
  | @scan ls l mid last markedUpper walk rest ih =>
    have inside : l < height := bounds
    have marked : Marked (ls l) id := by
      by_cases zero : l = 0
      · subst l
        have base := (ticket_quiescent ok.ownership (owner := actor) (by simp [ok.ticket])).2
        exact fun r read => ((ok.slots 0 inside).2 r read).mp base
      · exact markedUpper (by omega)
    have higher : Cache d k (preds.drop (l + 1)) :=
      fun p mem => cached p (List.mem_of_mem_drop mem)
    obtain ⟨u, trace, next, keep, gone⟩ :=
      walk_projects walk head name inside higher ok marked (.inl (initial_below head cached l))
    obtain ⟨v, trail, final, kept, absent⟩ := ih next (by omega)
    refine ⟨v, append_run trace trail, final, preserved_trans keep kept, ?_⟩
    intro j less
    by_cases eq : j = l
    · subst j; exact kept l inside gone
    · exact absent j (by omega)

/-- No agreement, absence certificates, retirement tickets or quiet-run
premises are required from the caller. The source completion flags and
per-step permissions suffice. -/
theorem physical_delete {d height id k thread sig preds ls last}
    (build : Build d height id ls sig)
    (completed : sig.finished = true) (notified : sig.notified = true)
    (head : d 0 = none) (name : d id = some k) (cached : Cache d k preds)
    (sweep : Sweep d height id k thread sig preds height ls last) :
    ¬TowerReachable last height id ∧
    ∃ retired, TowerRun height {} retired ∧ Match d height id last retired ∧
      retired.retirements = 1 ∧ retired.tickets = [] := by
  obtain ⟨w, actor, initialRun, ok⟩ := ready build completed notified
  obtain ⟨u, trace, final, _, absent⟩ := sweep_projects sweep head name cached ok (Nat.le_refl _)
  have unlinked : ∀ l < height, u.linked l = false := by
    intro l inside
    cases eq : u.linked l with
    | false => rfl
    | true => exact False.elim (absent l inside ((final.slots l inside).1.mp eq))
  have retire := TowerStep.retire u actor [] final.ticket unlinked
  have count := retirement_at_most_one (tower_step_invariant retire final.ownership)
  refine ⟨(tower_unreachable_iff _ _ _ (all_valid_represented final.valid)).mpr absent,
    _, append_run initialRun (append_run trace (.next retire (.done _))),
    ⟨final.valid, final.lower, tower_step_invariant retire final.ownership, final.slots⟩, ?_, rfl⟩
  dsimp at count ⊢
  omega

end Starfish.SkipList.Projection
