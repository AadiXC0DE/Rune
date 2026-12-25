# A first fix

A small Python project with one failing test, to see what Rune does before you let it into a
project of your own. It needs Python 3.8 or later and nothing else.

```sh
git clone --depth 1 https://github.com/AadiXC0DE/Rune
cp -r Rune/examples/first-fix first-fix && cd first-fix
git init -q && git add -A && git commit -qm start    # so that /undo can take it all back
python3 -m unittest                                  # test_every_cent_is_paid fails
rune "fix the failing test"
```

In Windows PowerShell:

```powershell
git clone --depth 1 https://github.com/AadiXC0DE/Rune
Copy-Item -Recurse Rune/examples/first-fix first-fix; cd first-fix
git init -q; git add -A; git commit -qm start
python -m unittest
rune "fix the failing test"
```

What you see, in this order:

1. The first time, a short list of model providers. Choose one; the sentence is kept and sent then.
2. Rune runs the test and reads `bill.py`, a line for each. In `auto`, the default, neither asks.
3. It changes `bill.py`; the lines it takes out and puts in are shown under the change.
4. It runs the test again and says in a sentence or two what was wrong. The line under the prompt
   shows the model and what it cost.

Then try:

- `/diff` shows the change, `/undo` takes it back.
- `why did the old line lose a cent?` asks about it without changing anything.
- `/quit` leaves. `rune resume last` opens the same conversation again.

The test should be as it was: Rune is told to fix the code, and it asks itself once more when a turn
changed an existing test.

`scripts/record-first-fix.py` records this session as an animation. The project has its own test in
`examples/test_examples.py`.
