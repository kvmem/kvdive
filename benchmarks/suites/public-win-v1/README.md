# `public-win-v1` — Public Daily-Use Windows Computer-Use Suite (20 Tasks)

This benchmark suite evaluates `kv-dive --eval-server` on **20 realistic daily-use Windows office and file-management tasks** drawn directly from three public Windows computer-use benchmarks:

1. **HITsz-TMG/WindowsWorld** (15 tasks — native Microsoft Excel, Word, PowerPoint, File Explorer, Calculator, Windows Terminal)
2. **showlab/WorldGUI** (2 PowerPoint tasks with procedurally generated pure-Python OOXML `.pptx` fixtures — zero binary blobs committed to Git)
3. **microsoft/WindowsAgentArena** (3 tasks — Word subscript formatting adapted to native Microsoft Word, File Explorer archive move, Notepad create & save)

## Safety & Determinism

- **Strict Sandbox Isolation**: Every run creates a temporary directory via `tempfile.mkdtemp(prefix="kvpub_")` and never modifies real Desktop, Documents, Downloads, Windows Settings, or browser user profiles. All Office apps and Explorer windows spawned by the suite are cleanly closed and the temporary directory is deleted on exit.
- **100% Deterministic Disk / OOXML Verification**: Zero LLM-as-judge. Every task verifies exact disk state or OpenXML structure (`xl/worksheets/sheet*.xml`, `xl/styles.xml`, `word/document.xml`, `word/styles.xml`, `ppt/slides/slide*.xml`).
- **Locale-Aware Collation & Formatting Checks**: Excel sorting accepts both Chinese Pinyin and Unicode ascending order while checking exact row tuple preservation; date checks accept both Excel 1900 date serial numbers and formatted date strings; currency checks inspect both built-in currency/accounting `numFmtId` and custom currency format codes.

## Task Inventory

| ID | Track | Upstream Source & ID | Task Summary |
|---|---|---|---|
| `P01` | `excel` | `WindowsWorld / win_hr__l1_001` | Sort `员工数据.xlsx` ascending by `部门` and save |
| `P02` | `excel` | `WindowsWorld / win_pro_l1_001` | Add task `最终评审` (`2024-06-10` to `2024-06-15`) in `项目计划表.xlsx` and save |
| `P03` | `excel` | `WindowsWorld / win_acc_l1_001` | Apply currency formatting to Column D (`D2:D6`) in `monthly_expenses.xlsx` and save |
| `P04` | `excel` | `WindowsWorld / win_sal_l1_001` | Filter `Region="East"` in `Q3_Sales_Report.xlsx`, copy to new sheet `East_Region_Summary`, save |
| `P05` | `word` | `WindowsWorld / win_soc_l2_004` | Replace `[活动名称]` with `2024夏季促销` and Save As `Summer_Sale_Wechat.docx` |
| `P06` | `word` | `WindowsWorld / win_adm_l1_003` | Apply Heading 1 (`标题 1`) to main title; set body to Calibri 11pt, 1.15 line spacing; save |
| `P07` | `word` | `WindowsAgentArena / 0b17a146-2934-46c7-8727-73ff6b6483e8-WOS` | Format `2` in `H2O` as subscript in Word and save |
| `P08` | `powerpoint` | `WindowsWorld / win_pro_l1_003` | Launch PowerPoint, create title slide (`Alpha Initiative`), save as `Q2项目总结.pptx` |
| `P09` | `powerpoint` | `WorldGUI / 300. PowerPoint Applying Transitions` | Set slide 2 transition to Push (`推进`) in procedurally generated `transitions_project.pptx` and save |
| `P10` | `powerpoint` | `WorldGUI / 306. PowerPoint Lists` | Select all 3 text lines and apply `1. 2. 3.` numbered list in procedurally generated `lists_project.pptx` and save |
| `P11` | `files-notepad` | `WindowsWorld / win_acc_l1_003` | Create subfolder `Tax_Returns_Audit` in `Financial_Records_2023` and copy all `.pdf` files |
| `P12` | `files-notepad` | `WindowsWorld / win_des_l1_003` | Find largest `.png` in `Design_Assets` and copy into new folder `Selected_Asset` |
| `P13` | `files-notepad` | `WindowsAgentArena / 0c9dda13-428c-492b-900b-f48562111f93-WOS` | Create `Archive` folder and move all `.docx` files into it (leaving `.txt` intact) |
| `P14` | `files-notepad` | `WindowsAgentArena / 366de66e-cbae-4d72-b042-26390db2b145-WOS` | Launch Notepad, type `This is a draft.`, save as `draft.txt` |
| `P15` | `cross-app` | `WindowsWorld / win_dat_l2_008` | Word + Calculator: compute average of 5 sales figures (`140`), fill `平均值：` in Word, save |
| `P16` | `cross-app` | `WindowsWorld / win_gen_l2_004` | Word + Calculator: compute days between `2024-03-01` and `2024-06-15` (`106`), append to Word, save |
| `P17` | `cross-app` | `WindowsWorld / win_acc_l2_003` | Excel -> Word: extract overdue (`逾期`) customers & amounts into new `催款清单.docx` |
| `P18` | `cross-app` | `WindowsWorld / win_pro_l2_006` | Word -> Excel: copy action item into `Action_Tracker.xlsx` new row with today's date, save |
| `P19` | `cross-app` | `WindowsWorld / win_mar_l2_004` | Word -> PowerPoint: extract 2 positive customer quotes into new `Customer_Testimonials.pptx` |
| `P20` | `cross-app` | `WindowsWorld / win_sof_l2_004` | Explorer + Windows Terminal: use `findstr` on `app.log` for `ERROR` lines -> `errors.txt` |

## Usage

Run inside an active Windows Interactive Session (Session 1) with `kv-dive.exe` built and KVMem serving on `http://127.0.0.1:18200`:

```powershell
# Fixture sanity check (verifies Office opens cleanly and unmodified files fail checks)
python benchmarks\suites\public-win-v1\run.py --fixture-smoke --tasks P01,P06,P09

# Full 20-task run
python benchmarks\suites\public-win-v1\run.py --label baseline --pause-ms 2000 --simulate-speech-ms 1500
```
