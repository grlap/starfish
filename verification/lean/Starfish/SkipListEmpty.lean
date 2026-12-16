import Starfish.SkipListMap

/-!
# Emptiness observations and helping at the front of a map

The three input snapshots of probe are the head load, the candidate's level-zero
word load and the optional value load. They need not be simultaneous. Only a
returning iteration supplies a witness. All earlier iterations can be discarded
once their helping actions have been shown to preserve the abstract map.
-/

namespace Starfish.SkipList.Map
open Starfish.SortedList.CAS

theorem head_chain {b s} (valid : Valid b s) :
    ∃ xs, s.nodes.chain = sentinel :: xs ∧
      s.nodes.heap 0 = some (encode sentinel (first xs)) := by
  have head := valid.head
  have rep := valid.inv.1
  cases eq : s.nodes.chain with
  | nil => simp [eq, HasSentinel] at head
  | cons c cs =>
    rw [eq, HasSentinel] at head
    have isHead : c = sentinel := by
      cases c
      simp [sentinel] at *
      grind
    subst c
    rw [eq, Represents] at rep
    exact ⟨cs, rfl, rep.1⟩

/-- No appeal to the map size counter or to a possibly detached tail. -/
theorem null_head {b s head} (valid : Valid b s)
    (readHead : s.nodes.heap 0 = some head) (null : head.next.ptr = none) :
    view s = fun _ => none := by
  obtain ⟨xs, chain, hr⟩ := head_chain valid
  have eq := Option.some.inj (readHead.symm.trans hr)
  subst head
  cases xs with
  | nil => simp [view, chain, lookup, sentinel]
  | cons c cs => simp [first, encode] at null

theorem retained_front {b s t es head id} (valid : Valid b s) (run : Run b s es t)
    (readHead : s.nodes.heap 0 = some head) (link : head.next.ptr = some id) :
    ∃ r k, t.nodes.heap id = some r ∧ r.key = some k := by
  obtain ⟨xs, chain, hr⟩ := head_chain valid
  have eq := Option.some.inj (readHead.symm.trans hr)
  subst head
  cases xs with
  | nil => simp [first, encode] at link
  | cons c cs =>
    have cid : c.id = id := Option.some.inj link
    subst id
    have rep : Represents s.nodes.heap (sentinel :: c :: cs) none := chain ▸ valid.inv.1
    have nonzero : c.id ≠ 0 := by
      have distinct := represents_nodup _ _ rep
      simp [sentinel] at distinct
      exact Ne.symm distinct.1.1
    obtain ⟨r, held, _⟩ := run_preserves run valid _ _ rep.2.1
    have ordinary := (run_refines run valid).1.ordinary c.id r held nonzero
    obtain ⟨k, hk⟩ := Option.ne_none_iff_exists'.mp ordinary
    exact ⟨r, k, held, hk⟩

/-- None means retry from HEAD. A marked edge and a tombstone cannot by
themselves certify emptiness, even if the saved successor is null. -/
def probe (b : Backend) (s t u : Snapshot) : Option Bool := do
  let head ← s.nodes.heap 0
  match head.next.ptr with
  | none => some true
  | some id =>
    let r ← t.nodes.heap id
    if r.next.tag ≠ .live then none
    else if b = .entry ∧ u.slots id = none then none
    else some false

/-- Linearization witnesses for an arbitrary returning iteration. True is
witnessed by the head load. False is witnessed by the unmarked link load:
a later non-null value rules out any earlier claim of that allocation. -/
theorem probe_sound {b s t u es fs answer} (valid : Valid b s)
    (firstRun : Run b s es t) (secondRun : Run b t fs u)
    (result : probe b s t u = some answer) :
    (answer = true ∧ view s = fun _ => none) ∨
    (answer = false ∧ ∃ k v, view t k = some v) := by
  obtain ⟨xs, _, readHead⟩ := head_chain valid
  cases link : first xs with
  | none =>
    have yes : answer = true := by simpa [probe, readHead, encode, link] using result.symm
    exact .inl ⟨yes, null_head valid readHead link⟩
  | some id =>
    obtain ⟨r, k, hr, hk⟩ := retained_front valid firstRun readHead link
    have validT := (run_refines firstRun valid).1
    have live : r.next.tag = .live := by
      apply Classical.byContradiction
      intro dead
      simp [probe, readHead, encode, link, hr, dead] at result
    have full : t.slots id ≠ none := by
      cases b with
      | pair => exact validT.pair rfl id r hr (by simp [hk])
      | entry =>
        intro claimed
        have gone := no_revival secondRun validT hr claimed
        simp [probe, readHead, encode, link, hr, gone] at result
    have no : answer = false := by
      simp [probe, readHead, encode, link, hr, live] at result
      grind
    obtain ⟨v, hv⟩ := Option.ne_none_iff_exists'.mp full
    exact .inr ⟨no, k, v, (lookup_live validT.inv validT.complete hr live hk).trans hv⟩

/-- The first node can change while the reader is stopped. Only a successful
CAS against the original identity bypasses anything. The saved successor is
then still correct, including when the mark points to a Pair replacement. -/
theorem help_front {b s t es id r thread} (valid : Valid b s) (run : Run b s es t)
    (observed : s.nodes.heap id = some r) (marked : r.next.tag ≠ .live)
    (won : (execute t.nodes.heap
      ⟨thread, 0, ⟨some id, .live⟩, ⟨r.next.ptr, .live⟩⟩).2 = .success) :
    ∃ u, Move b .silent t u ∧ view u = view t ∧
      execute t.nodes.heap ⟨thread, 0, ⟨some id, .live⟩, ⟨r.next.ptr, .live⟩⟩ =
        (u.nodes.heap, .success) := by
  have validT := (run_refines run valid).1
  obtain ⟨xs, chain, head⟩ := head_chain validT
  obtain ⟨_, now, _, frozen⟩ := run_preserves run valid id r observed
  rw [frozen marked] at now
  have link : first xs = some id := by
    by_cases found : first xs = some id
    · exact found
    · simp [execute, head, encode, sentinel, found] at won
  cases xs with
  | nil => cases link
  | cons c cs =>
    have cid : c.id = id := Option.some.inj link
    have rep : Represents t.nodes.heap (sentinel :: c :: cs) none := chain ▸ validT.inv.1
    have hr := rep.2.1
    rw [cid, now] at hr
    have eq := Option.some.inj hr
    subst r
    have dead : c.tag ≠ .live := marked
    let u : Snapshot := ⟨⟨unlinkHeap t.nodes.heap sentinel cs, sentinel :: cs⟩, t.slots⟩
    have step : Move b .silent t u := by
      simpa only [List.nil_append, ← chain] using
        Move.snip (b := b) t.nodes.heap t.slots [] cs sentinel c rfl dead
    exact ⟨u, step, move_refines step validT, by
      simpa only [cid, sentinel, encode] using
        unlink_is_cas t.nodes.heap [] cs sentinel c thread rep rfl⟩

/-- The reader can finish an entry's logical mark long after observing its
tombstone. Even when the target is no longer first, a matching live word is
enough. Neither the old value nor a new binding for that key can be lost. -/
theorem help_claim {s t es id old r thread} (valid : Valid .entry s)
    (run : Run .entry s es t) (observed : s.nodes.heap id = some old)
    (ordinary : id ≠ 0) (claimed : s.slots id = none)
    (current : t.nodes.heap id = some r) (live : r.next.tag = .live) :
    ∃ k u, Move .entry (.edit k none none) t u ∧ view u = view t ∧
      execute t.nodes.heap ⟨thread, id, r.next, ⟨r.next.ptr, .deleted⟩⟩ =
        (u.nodes.heap, .success) := by
  have validT := (run_refines run valid).1
  have gone := no_revival run valid observed claimed
  obtain ⟨k, key⟩ := Option.ne_none_iff_exists'.mp (validT.ordinary id r current ordinary)
  obtain ⟨xs, c, ys, chain, cid, cl, ck, tail⟩ :=
    matching_window t.nodes id r.next r validT.inv.1 validT.complete current rfl live
  have claimedNow : t.slots c.id = none := cid ▸ gone
  let u : Snapshot := ⟨⟨markHeap t.nodes.heap c ys,
    xs ++ { c with tag := .deleted } :: ys⟩, t.slots⟩
  have step : Move .entry (.edit k none none) t u := by
    simpa only [← chain, claimedNow] using
      Move.mark (b := .entry) t.nodes.heap t.slots xs ys c k cl (ck.trans key) (fun _ => claimedNow)
  obtain ⟨absent, effect⟩ := move_refines step validT
  refine ⟨k, u, step, ?_, ?_⟩
  · rw [effect]
    funext j
    by_cases eq : j = k <;> simp [put, eq, absent]
  · have word : r.next = ⟨first ys, .live⟩ := by rw [tail, ← live]
    have rep : Represents t.nodes.heap (xs ++ c :: ys) none := chain ▸ validT.inv.1
    simpa only [cid, word] using mark_is_cas t.nodes.heap xs ys c thread rep cl

end Starfish.SkipList.Map
