import Starfish.SkipListMap

/-!
# Delayed map accounting

Pending increments and decrements are ghost obligations. The model permits
each payment to lag its membership change and to overtake other payments.
It assumes unbounded integer arithmetic and reads the current counter.
-/

namespace Starfish.SkipList.Map

def weight : Option Nat → Int
  | none => 0
  | some _ => 1

def delta : Change → Int
  | .silent => 0
  | .edit _ old new => weight new - weight old

/-- Count present keys strictly below n, independent of any list layout. -/
def count (m : Table) : Nat → Int
  | 0 => 0
  | n + 1 => count m n + weight (m n)

def Size (m : Table) (total : Int) : Prop :=
  ∃ bound, (∀ j ≥ bound, m j = none) ∧ ∀ n ≥ bound, count m n = total

theorem count_put (m : Table) (k : Nat) (new : Option Nat) (n : Nat) :
    count (put m k new) n = count m n + (if k < n then weight new - weight (m k) else 0) := by
  induction n with
  | zero => simp [count]
  | succ n ih =>
    rw [count, ih, count]
    by_cases eq : n = k
    · subst n
      simp [put]
      omega
    · simp only [put, if_neg eq]
      split <;> split <;> omega

theorem size_change {e m n z} (step : Applies e m n) (size : Size m z) :
    Size n (z + delta e) := by
  cases e with
  | silent =>
    change n = m at step
    simpa [step, delta] using size
  | edit k old new =>
    obtain ⟨was, now⟩ := step
    obtain ⟨bound, finite, total⟩ := size
    refine ⟨max bound (k + 1), ?_, ?_⟩
    · intro j hj
      rw [now, put, if_neg (by omega)]
      exact finite j (by omega)
    · intro i hi
      rw [now, count_put, if_pos (by omega), total i (by omega), was]
      rfl

def owe (e : Change) (pending : List Int) :=
  if delta e = 0 then pending else delta e :: pending

/-- Each successful insertion or logical removal creates one pending change.
Any one outstanding change may be paid exactly once. A helper cannot take an
extra decrement for the same removal. -/
inductive Accounting (b : Backend) : Snapshot → Int → List Int → Prop where
  | start : Accounting b empty 0 []
  | mutate {s t counter pending e} (run : Accounting b s counter pending) (move : Move b e s t) :
      Accounting b t counter (owe e pending)
  | pay {s counter xs d ys} (run : Accounting b s counter (xs ++ d :: ys)) :
      Accounting b s (counter + d) (xs ++ ys)

theorem balance {b s counter pending} (run : Accounting b s counter pending) :
    Valid b s ∧ Size (view s) (counter + pending.sum) := by
  induction run with
  | start =>
    refine ⟨empty_valid _, 0, fun _ _ => rfl, ?_⟩
    intro n _
    induction n with
    | zero => rfl
    | succ n ih => simpa [count, view, empty, Starfish.SortedList.CAS.initial, lookup,
        Starfish.SortedList.CAS.sentinel, weight] using ih (Nat.zero_le n)
  | @mutate s t counter pending e _ move ih =>
    have size := size_change (move_refines move ih.1) ih.2
    have eq : counter + (owe e pending).sum = counter + pending.sum + delta e := by
      unfold owe
      split
      · omega
      · rw [List.sum_cons]
        omega
    exact ⟨move_valid move ih.1, eq.symm ▸ size⟩
  | @pay s counter xs d ys _ ih =>
    have eq : counter + d + (xs ++ ys).sum = counter + (xs ++ d :: ys).sum := by
      simp only [List.sum_append, List.sum_cons]
      omega
    rw [eq]
    exact ih

theorem settled_size {b s counter} (run : Accounting b s counter []) :
    Size (view s) counter := by
  simpa using (balance run).2

end Starfish.SkipList.Map
