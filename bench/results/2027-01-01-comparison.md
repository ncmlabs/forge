# Authoring benchmark before and after #885 and #886

Model: deepseek-v4.1-flash, 30 specs per run, all runs on 2027-01-01 with the same harness and specs.

| | Before (`86a3243`), 6 runs | After (`5614bb1`), 3 runs |
| --- | --- | --- |
| Checks clean on the first draft | 150 of 180 (83%) | 84 of 90 (93%) |
| Checks clean within three attempts | 164 of 180 (91%) | 87 of 90 (97%) |
| Correct output | 155 of 180 (86%) | 85 of 90 (94%) |

First drafts per run: before 25, 22, 26, 26, 27, 24; after 28, 28, 28.
Correct per run: before 25, 24, 27, 27, 26, 26; after 26, 29, 30.

What changed in between: `forge check` rejects unknown built-in functions and methods and names the right form (#885), a second `needs` line is named with the line to write (#886), and the card given to the model lists all built-in members and says that there is one `needs` line.

How to read it:

- Runs 4 to 6 of "before" were made after the change, as a control against a change on the model's side.
- A first set of three "after" runs reached 87 of 90 first drafts and 89 of 90 correct. It is not counted: the card's new example for `needs` was almost the line that spec 07 asks for. The example is now a neutral one, and the runs above use it.
- The card was improved after looking at failures on these same specs, so the gain on other programs may be smaller.
- One model and three runs after the change; the difference between single runs is up to four specs.

Files: `2027-01-01-deepseek-v4.1-flash-run1` to `run6` (before) and `-new-run1` to `-new-run3` (after).
