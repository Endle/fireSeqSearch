# Obsidian topic review, 1 January 2027

## After the changes

The revised pages answer **all 20 of the same lookups** directly. The last missing detail was the $351.99 net spend. The “Repayment” section of `Budget/Household spending.md` embeds `![[Daily/2026-12-15#^bean-debt]]`. That block identifies Costco. Reading the embedded line gives the generator the context to include the net amount below it.

| Page | Direct answers before → after | Entries before → after | Assigned notes linked after | Entries in Other after |
| --- | ---: | ---: | ---: | ---: |
| Halifax | 2 → 5 | 24 → 42 | 18/18 | 3 |
| Video games | 4 → 5 | 61 → 67 | 26/26 | 9 |
| T&T | 3 → 5 | 22 → 22 | 15/15 | 0 |
| Costco | 2 → 5 | 27 → 43 | 23/23 | 3 |
| **Total** | **11 → 20** | **134 → 174** | **82/82** | **15** |

- Halifax now gives the overnight cities, the ferry to Dartmouth and the June 21 buffer. The escaped table link in `Plan.md` resolves with the alias “Drive to Halifax”.
- Video games ties $790.99 to the NS2 bundle. The December 30 result identifies the writer's first run under two minutes, 1:59.76, separately from Mei's 1:59.90. The scarecrow name is a plan.
- T&T keeps the route in order and identifies the two pineapple buns for next Saturday. The contents note lists the two stores without inventing an order for those visits.
- Costco includes the writer's $33 share and the conditional January 9 trip. All entries use English. The December 30 entry still compresses the accounting mistake into “double-counting Mei's Costco bean transfer”, which loses the distinction between initially recording a half share and later subtracting a repayment.

All 187 links resolved across the four files, including 11 in “Your pages”. The same 58 distinct notes were represented. The $13 repayment now appears once with both sources. The additional detail costs **40 more entries**. Some repeat a fact across different notes, including the PS5 purchase and the race times. A separate trial asking the model which lines to drop would have removed the $13 repayment, so I left that approach out.

I used the same Qwen4 server and a copy of the mock vault. I started over on the four topic pages for the new prompts, then reused the saved answers for unchanged passages while testing consolidation and date splitting. A second run with the final cache reproduced every entry and section. I checked that all four originals matched their last generated copies before replacing them and verified that the running server returned the same sections as the trial.

This is a manual check on the examples used to tune the changes. The 20/20 result measures how easy those facts are to find on these specific pages. The additional raw mentions outside the assigned notes remain outside this test.

## Original review

The four pages worked well as indexes into the Toronto mock vault. All 147 links resolved to existing files, and a linked note contained the answer to every lookup below. The weakest entries made it hard to choose which link to follow. For example, the Costco page groups a cardboard mock-up, a console order and a receipt under the single entry `Costco/Shopping log`.

### Sample and counts

From the 11 listed topics without pages, I drew two from Experiences and opinions and two from Records using Python's `random.Random(1532609832).sample` in server order, personal topics first. The running server used local Qwen4. I retained the existing topic assignments and generated only the four new pages. The figures describe this run on a fictional, heavily linked vault.

| Page | Entries | Assigned notes linked by entries | Entries in Other | Direct answers out of 5 |
| --- | ---: | ---: | ---: | ---: |
| Halifax | 24 | 18/18 | 4 | 2 |
| Video games | 61 | 26/26 | 6 | 4 |
| T&T | 22 | 15/15 | 2 | 3 |
| Costco | 27 | 23/23 | 1 | 2 |
| **Total** | **134** | **82/82** | **13** | **11** |

The 82 assignments represent 58 distinct notes. The entry bodies contain 136 links, plus 11 in “Your pages”. The counts in the Markdown matched the panel's parsed entries. No two entries on the same page had exactly the same wording after ignoring case.

**The coverage count measures notes already assigned to a topic.** I also checked for the topic names in the raw Markdown of the 105 non-template notes. Two further notes mention Halifax and six mention Costco. Some are passing mentions, but `Car maintenance/Fuel log.md` line 17 has a $380 Halifax fuel estimate and `Home/Home.md` line 7 connects the $364.99 Costco charge to the $13 grocery share. Neither appears under the respective topic.

### What a reader can find

I chose five concrete lookups per topic from the source notes. A direct answer requires one entry to identify the fact in context, allowing its section and linked note title. A partial answer has a useful fragment but lacks the identifying detail. All 20 answers were in notes linked from the body. The 11 direct, 2 partial and 7 missing answers measure how much detail survived on the index page. This small manual check does not measure search ranking or factual accuracy across the vault.

| Page | Directly visible | Partial | Requires opening a note |
| --- | --- | --- | --- |
| Halifax | June 12–20, $2,600 for two or $1,300 each | — | Montréal and Edmundston as overnight stops, ferry to Dartmouth, June 21 as a buffer |
| Video games | Best Buy PS5 for $734.49, shipping $25.51, personal best 1:59.76, watering can in the red chest | $790.99 appears several times without an explicit Switch 2 or NS2 label on those entries | — |
| T&T | November 21 basket $17, chives for Sunday dumplings, last calamansi used in two half-size ginger fizzes | Two buns, missing the Saturday plan's pineapple variety | Produce → tofu → wrappers → bakery |
| Costco | Machine $338.99 after tax, Mei repaid $13 | — | Net $351.99, writer's November share $33, tentative January 9 run |

### What to fix first

1. **Keep Obsidian link text and section context.** In `Daily/2026-12-11.md`, the alias “NS2 bundle” becomes just `[[Video games/Console shopping]]` in the model input. In `Budget/Household spending.md`, the Costco excerpt contains only the C1213 heading. The amount and repayment are below it. Keep the canonical path for grouping, preserve the alias in the text, and include the relevant Markdown section when its heading carries the label. Also handle escaped table separators. The Halifax link in `Plan.md` line 12 picked up a trailing backslash in the panel excerpt. See [vault normalization](../fire_seq_search_server/src/knowledge_base/obsidian.rs) and [passage selection](../fire_seq_search_server/src/knowledge_base/topics.rs).
2. **Check factual support before making entries more specific.** T&T line 19 says the walk happened after a big Costco shop. Its source, `Contents.md` line 10, simply lists two shopping options. Video games line 30 treats the planned name “Glove” as already assigned. Costco line 17 describes subtracting a transfer twice. The December 30 note says the writer recorded only their half and then deducted the repayment again. Keep the distinction between an intention, an event and an inference.
3. **Improve the labels readers scan.** Eight of 27 Costco entries contain Chinese despite the English sources. Line 18 is only a path shared by three notes. In Video games, two Mario Kart entries and a Switch 2 entry sit in Other (lines 80, 82 and 83), and the fridge time recurs in lines 15, 19 and 21. Halifax repeats the ferry postcard for Jules twice in a three-entry section. Merge equivalent entries while keeping all supporting links and distinct details such as whose race time it was.

### Small prompt comparison

I replayed [the combination step](../fire_seq_search_server/src/knowledge_base/entries.rs) on three notes where the individual entries had been shortened. I verified that the candidate lists and order matched the stored keys, then used the same model, temperature zero and three-entry limit. The original prompt reproduced the saved entries after removal of the topic prefix. The alternative asked for English, searchable names, dates, quantities or places tied to events, and a distinction between plans and completed actions.

| Source | Candidates → published entries | Alternative result |
| --- | ---: | --- |
| Halifax/Road trip from Toronto | 9 → 3 | Recovered Dartmouth and lunch. Still lacked the overnight cities, which were already missing from the candidates. |
| T&T/Market list | 6 → 2 | Recovered the Saturday tofu, scallions and two pineapple buns. Failed to preserve the shopping route in order. |
| Costco/Shopping log | 4 → 2 | Repeated an earlier extraction error as “$33 each”. The actual $50 bill was split $33 and $17, and Mei shared the rice and oats only. |

**The $33-each error occurred in the trial and the intermediate candidates. It does not appear on the published Costco page.** The comparison changed several instructions together and used three selected notes. It supports checking names, amounts and who did what against the original passage before adopting a more detailed prompt. No live prompts or generated entries were changed by the comparison.
