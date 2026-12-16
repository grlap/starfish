import Starfish.SkipListMap

/-!
# Delayed candidates and same-key replacement chains

Start at an observed live candidate. Each resolver hop can be separated
from the next one by an arbitrary number of map moves. A negative result
must be justified somewhere in this interval, even after reinsertion.
-/

namespace Starfish.SkipList.Map

open Starfish.SortedList.CAS

/-- The saved carrier leads to the current structural binding through zero
or more frozen UPDATE links, including links on detached records. -/
inductive Tracks (b : Backend) (s : Snapshot) (k : Nat) : Nat → Prop where
  | clean {id next} (read : s.nodes.heap id = some ⟨some k, ⟨next, .live⟩⟩) :
      Tracks b s k id
  | link {id target} (mode : b = .pair)
      (read : s.nodes.heap id = some ⟨some k, ⟨some target, .updated⟩⟩)
      (tail : Tracks b s k target) : Tracks b s k id

theorem clean_tracks {b e s t k id next}
    (move : Move b e s t) (valid : Valid b s)
    (read : s.nodes.heap id = some ⟨some k, ⟨next, .live⟩⟩)
    (present : view t k ≠ none) : Tracks b t k id := by
  have effect := move_refines move valid
  cases move with
  | publish h vs xs ys p f key v fresh pl fl fk lower upper =>
    by_cases eq : id = p.id
    · have hp := ((represents_append h xs (p :: ys) none).mp valid.inv.1).2.1
      apply Tracks.clean (next := some f.id)
      simp only [insertHeap, write, encode] at *
      grind
    · apply Tracks.clean (next := next)
      simp only [insertHeap, write] at *
      grind
  | splice h vs xs ys c f key v mode fresh cl ck fl fk =>
    by_cases eq : id = c.id
    · have hc := ((represents_append h xs (c :: ys) none).mp valid.inv.1).2.1
      refine .link (target := f.id) mode ?_ (.clean (next := first ys) ?_)
      all_goals
        simp only [updateHeap, write, encode] at *
        grind
    · apply Tracks.clean (next := next)
      simp only [updateHeap, write] at *
      grind
  | mark h vs xs ys c key cl ck claimed =>
    have hc := ((represents_append h xs (c :: ys) none).mp valid.inv.1).2.1
    have ne : id ≠ c.id := by
      intro eq
      have same : k = key := by
        simp only [encode] at *
        grind
      obtain ⟨_, post⟩ := effect
      apply present
      rw [post, put, if_pos same]
    exact .clean (next := next) (by simp only [markHeap, write, if_neg ne]; exact read)
  | snip h vs xs ys p c pl marked =>
    by_cases eq : id = p.id
    · have hp := ((represents_append h xs (p :: c :: ys) none).mp valid.inv.1).2.1
      apply Tracks.clean (next := first ys)
      simp only [unlinkHeap, write, encode] at *
      grind
    · exact .clean (next := next) (by simp only [unlinkHeap, write, if_neg eq]; exact read)
  | value | idle => exact .clean read

theorem move_tracks {b e s t k id} (move : Move b e s t) (valid : Valid b s)
    (path : Tracks b s k id) (present : view t k ≠ none) : Tracks b t k id := by
  induction path with
  | clean read => exact clean_tracks move valid read present
  | link mode read _ ih =>
    obtain ⟨_, now, _, frozen⟩ := run_preserves (.next move (.done _)) valid _ _ read
    rw [frozen (by simp)] at now
    exact .link mode now ih

/-- Miss after a candidate was obtained. A DELETE or a null value ends
the attempt. UPDATE advances the cursor, and interference can occur before
any read. This also covers a losing CAS returning the marked word. -/
inductive Miss (b : Backend) : Snapshot → Nat → List Change → Snapshot → Prop where
  | stop {s : Snapshot} {id r} (read : s.nodes.heap id = some r)
      (reason : r.next.tag = .deleted ∨ (b = .entry ∧ s.slots id = none)) :
      Miss b s id [] s
  | follow {s : Snapshot} {id key target es t}
      (read : s.nodes.heap id = some ⟨key, ⟨some target, .updated⟩⟩)
      (rest : Miss b s target es t) : Miss b s id es t
  | interfere {s id e u es t} (move : Move b e s u) (rest : Miss b u id es t) :
      Miss b s id (e :: es) t

theorem miss_run {b s id es t} (miss : Miss b s id es t) : Run b s es t := by
  induction miss with
  | stop => exact .done _
  | follow _ _ ih => exact ih
  | interfere move _ ih => exact .next move ih

/-- The witness splits the actual sequence of changes. In particular,
a later insertion of the same key does not invalidate an earlier miss. -/
theorem miss_witness {b s id es t k} (miss : Miss b s id es t) (valid : Valid b s)
    (path : Tracks b s k id) :
    ∃ before after u, es = before ++ after ∧ Run b s before u ∧ Run b u after t ∧
      view u k = none := by
  induction miss with
  | @stop s id r read reason =>
    refine ⟨[], [], s, rfl, .done _, .done _, ?_⟩
    cases path with
    | clean h =>
      rw [h] at read
      cases read
      rw [lookup_live valid.inv valid.complete h rfl rfl]
      exact (reason.resolve_left (by simp)).2
    | link mode h _ => grind
  | follow read rest ih =>
    apply ih valid
    cases path with
    | clean => grind
    | link mode h tail =>
      rw [h] at read
      cases read
      exact tail
  | @interfere s id e u es t move rest ih =>
    by_cases present : view u k ≠ none
    · obtain ⟨xs, ys, w, eq, left, right, absent⟩ :=
        ih (move_valid move valid) (move_tracks move valid path present)
      exact ⟨e :: xs, ys, w, by simp [eq], .next move left, right, absent⟩
    · exact ⟨[e], es, u, rfl, .next move (.done _), miss_run rest, by simpa using present⟩

/-- Pair stores the value inline. No later move can overwrite that field
on a protected carrier, even after the replacement or delete mark. -/
theorem pair_value_stable {s t es id r} (run : Run .pair s es t)
    (valid : Valid .pair s) (read : s.nodes.heap id = some r) :
    t.slots id = s.slots id := by
  induction run generalizing r with
  | done => rfl
  | next move rest ih =>
    obtain ⟨_, now, _⟩ := run_preserves (.next move (.done _)) valid id r read
    rw [ih (move_valid move valid) now]
    cases move <;> grind [put]

/-- Pair reads linearize at the unmarked link load. A successful MapEntry
read linearizes at the value load, possibly after intervening updates. -/
theorem read_binding {b s t es id r k v} (valid : Valid b s) (run : Run b s es t)
    (read : s.nodes.heap id = some r) (key : r.key = some k)
    (live : r.next.tag = .live) (found : t.slots id = some v) :
    (b = .pair ∧ view s k = some v) ∨ (b = .entry ∧ view t k = some v) := by
  cases b with
  | pair =>
    rw [pair_value_stable run valid read] at found
    exact .inl ⟨rfl, (lookup_live valid.inv valid.complete read live key).trans found⟩
  | entry =>
    obtain ⟨r', now, same, _⟩ := run_preserves run valid id r read
    have validT := (run_refines run valid).1
    have clean := validT.entry rfl id r' now (by simp [found])
    exact .inr ⟨rfl, (lookup_live validT.inv validT.complete now clean (same.trans key)).trans found⟩

end Starfish.SkipList.Map
