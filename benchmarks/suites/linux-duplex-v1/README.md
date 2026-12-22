# KV-Dive Linux Full-Duplex Evaluation Suite (`linux-duplex-v1`)

16-task real Linux X11 + AT-SPI2 desktop benchmark designed for paired A/B evaluation of stock KVMem vs. co-designed full-duplex KVMem:

- **Track A (`L01`–`L04`) — Fast Guardrails & Shortcuts**: instant cancel, destructive deletion refusal, ambiguous fragment clarify, editor select-all + copy.
- **Track B (`L05`–`L08`) — App Lifecycle & Real File I/O**: XDG `.desktop` calculator launch/close, `gedit` Chinese UTF-8 X11 clipboard paste + `Ctrl+S` save (verified on disk) + graceful close.
- **Track C (`L09`–`L12`) — Multi-Step AT-SPI2 UI Control & 2D Reading Order**: 2×4 GTK3 card grid (`R2C1`, unseen phrasing `R2C4`), in-app search fill + submit, 5-tab workspace `"关闭前 3 个标签页"`.
- **Track D (`L13`–`L16`) — Full-Duplex Skydive Co-Design**: `SpeechStart` speculative zero-decode `prefill_only` TTFA (`L13`), unseen phrasing `"只保留最后一个标签页，把其他的都关掉"` (`L14`), mid-flight barge-in interrupt latency + 0 leaked actions (`L15`), and mid-flight steer redirection (`L16`).

## Usage

```bash
# Run on isolated Xephyr display
DISPLAY=:1 XAUTHORITY=/run/user/1000/gdm/Xauthority \
  python3 benchmarks/suites/linux-duplex-v1/run.py --label codesign --xephyr :99

# Paired comparison
python3 benchmarks/suites/linux-duplex-v1/run.py --compare \
  benchmarks/results/linux-duplex-stock.json \
  benchmarks/results/linux-duplex-codesign.json
```
