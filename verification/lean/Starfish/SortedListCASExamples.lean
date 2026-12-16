import Starfish.SortedListCAS

/-!
Kernel-checked executable schedules for the heap/CAS model. These schedules
exercise cached words across interference; they are examples, not exhaustive
schedule exploration or a proof of Rust's traversal program.
-/

namespace Starfish.SortedList.CAS.Examples

def materialize : List Cell → Heap
  | [] => fun _ => none
  | x :: xs => write (materialize xs) x.id (encode x (first xs))

def ten : Cell := ⟨1, some 10, .live⟩
def twenty : Cell := ⟨2, some 20, .live⟩
def thirty : Cell := ⟨3, some 30, .live⟩
def fifteen : Cell := ⟨4, some 15, .live⟩
def replacement : Cell := ⟨5, some 20, .live⟩

def startChain := [sentinel, ten, twenty, thirty]
def startHeap := materialize startChain

-- Thread 0 retains this unlink attempt while thread 1 changes its predecessor.
def savedUnlink : Attempt := ⟨0, 1, ⟨some 2, .live⟩, ⟨some 3, .live⟩⟩
def deleteTwenty : Attempt := ⟨0, 2, ⟨some 3, .live⟩, ⟨some 3, .deleted⟩⟩
def markedHeap := (execute startHeap deleteTwenty).1
def markedChain := [sentinel, ten, { twenty with tag := .deleted }, thirty]

example : (execute startHeap deleteTwenty).2 = .success := by decide
example : Represents markedHeap markedChain none := by decide
example : visible markedChain = [10, 30] := by decide

-- Logically absent does not mean safe to retire: the root still reaches node 2.
example : Reachable markedHeap (some 0) 2 := by
  exact (reachable_iff_mem markedHeap markedChain 2 (by decide)).mpr (by decide)

def initializedHeap := write markedHeap fifteen.id (encode fifteen (some twenty.id))
def insertFifteen : Attempt := ⟨1, 1, ⟨some 2, .live⟩, ⟨some 4, .live⟩⟩
def interveningHeap := (execute initializedHeap insertFifteen).1
def interveningChain := [sentinel, ten, fifteen, { twenty with tag := .deleted }, thirty]

-- The insertion CAS can succeed even though its successor was marked meanwhile.
example : (execute initializedHeap insertFifteen).2 = .success := by decide
example : Represents interveningHeap interveningChain none := by decide
example : (execute interveningHeap savedUnlink).2 = .mismatch ⟨some 4, .live⟩ := by decide
example : Reachable interveningHeap (some 0) 2 := by
  exact (reachable_iff_mem interveningHeap interveningChain 2 (by decide)).mpr (by decide)

-- Retrying through the actual predecessor snips the marked node.
def recoveredUnlink : Attempt := ⟨0, 4, ⟨some 2, .live⟩, ⟨some 3, .live⟩⟩
def recoveredHeap := (execute interveningHeap recoveredUnlink).1
def recoveredChain := [sentinel, ten, fifteen, thirty]

example : (execute interveningHeap recoveredUnlink).2 = .success := by decide
example : Represents recoveredHeap recoveredChain none := by decide
example : visible recoveredChain = [10, 15, 30] := by decide
example : ¬Reachable recoveredHeap (some 0) 2 := by
  rw [show some 0 = first recoveredChain from rfl,
    reachable_iff_mem recoveredHeap recoveredChain 2 (by decide)]
  decide
example : recoveredHeap 2 = markedHeap 2 := by decide

-- The same pointer with a different owner mark MUST fail the saved CAS.
def frozenPredHeap := (execute markedHeap
  ⟨2, 1, ⟨some 2, .live⟩, ⟨some 2, .deleted⟩⟩).1
example : (execute frozenPredHeap savedUnlink).2 = .mismatch ⟨some 2, .deleted⟩ := by decide

-- Node-replacement UPDATE atomically hides the old node and publishes a new
-- identity of the same key. A stale DELETE of the old word cannot then win.
def updateInitialized := write startHeap replacement.id (encode replacement (some 3))
def updateTwenty : Attempt := ⟨1, 2, ⟨some 3, .live⟩, ⟨some 5, .updated⟩⟩
def updatedHeap := (execute updateInitialized updateTwenty).1
def updatedChain := [sentinel, ten, { twenty with tag := .updated }, replacement, thirty]

example : (execute updateInitialized updateTwenty).2 = .success := by decide
example : Represents updatedHeap updatedChain none := by decide
example : visible updatedChain = [10, 20, 30] := by decide
example : (execute updatedHeap deleteTwenty).2 = .mismatch ⟨some 5, .updated⟩ := by decide

-- Conversely, DELETE winning first prevents UPDATE of that old identity.
example : (execute markedHeap updateTwenty).2 = .mismatch ⟨some 3, .deleted⟩ := by decide

-- A weak CAS may fail despite equal words; that failure changes no shared data.
example : (execute startHeap deleteTwenty true).2 = .spurious := by decide
example : (execute startHeap deleteTwenty true).1 2 = startHeap 2 := by decide

example : Step 0 .silent ⟨startHeap, startChain⟩
    ⟨(execute startHeap deleteTwenty true).1, startChain⟩ := by
  exact Step.failed startHeap startChain deleteTwenty true
    ⟨encode twenty (some thirty.id), by decide⟩ (by decide)

-- The same concrete schedule also inhabits the checked mutation relation.
example : Step 0 (.erase 20) ⟨startHeap, startChain⟩ ⟨markedHeap, markedChain⟩ := by
  exact Step.mark startHeap [sentinel, ten] [thirty] twenty 20 0 rfl rfl

example : Step 1 (.insert 15) ⟨markedHeap, markedChain⟩
    ⟨interveningHeap, interveningChain⟩ := by
  exact Step.insert markedHeap [sentinel] [{ twenty with tag := .deleted }, thirty]
    ten fifteen 15 1 (by decide) rfl rfl rfl (by decide) (by decide)

example : Step 0 .silent ⟨interveningHeap, interveningChain⟩
    ⟨recoveredHeap, recoveredChain⟩ := by
  exact Step.unlink interveningHeap [sentinel, ten] [thirty] fifteen
    { twenty with tag := .deleted } 0 rfl (by decide)

-- A nonempty execution from the real model's initial sentinel: the trace
-- theorem is exercised through insertion, marking and physical unlinking.
def one : State := ⟨insertHeap initial.heap sentinel ten [], [sentinel, ten]⟩
def two : State := ⟨insertHeap one.heap ten twenty [], [sentinel, ten, twenty]⟩
def deleting : State :=
  ⟨markHeap two.heap ten [twenty], [sentinel, { ten with tag := .deleted }, twenty]⟩
def cleaned : State := ⟨unlinkHeap deleting.heap sentinel [twenty], [sentinel, twenty]⟩

theorem demoExecution : Execution [.insert 10, .insert 20, .erase 10, .silent] initial cleaned := by
  apply Execution.next (Step.insert initial.heap [] [] sentinel ten 10 0
    (by decide) rfl rfl rfl (by decide) (by decide))
  apply Execution.next (Step.insert one.heap [sentinel] [] ten twenty 20 1
    (by decide) rfl rfl rfl (by decide) (by decide))
  apply Execution.next (Step.mark two.heap [sentinel] [twenty] ten 10 0 rfl rfl)
  apply Execution.next (Step.unlink deleting.heap [] [twenty] sentinel
    { ten with tag := .deleted } 1 rfl (by decide))
  exact Execution.done cleaned

example : Invariant cleaned ∧ visible cleaned.chain = [20] := by
  have h := execution_from_empty demoExecution
  exact ⟨h.1, by simpa [abstractRun, abstractStep, insert, erase] using h.2.2.2.2⟩

end Starfish.SortedList.CAS.Examples
