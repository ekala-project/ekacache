// -*- mode: Bluespec; -*-
/**
 * Runs of spec/blocks.qnt for the store replay (crates/ekacached/tests/blocks_itf.rs).
 *
 * The model's own `step` restarts as often as it does anything else, and every PUT needs a
 * reserve, a write per record and a publish, so its traces rarely publish anything. `longStep`
 * takes the same actions with the same arguments, but fails a write, crashes or restarts
 * cleanly only when `roll` allows it (each one time in 12). Every `longStep` is a `step`, so
 * these traces are behaviours of the unchanged model.
 *
 *   quint run tests/itf-wrappers/blocks_long.qnt --step=longStep --mbt \
 *     --out-itf='tests/itf/blocks/t{seq}.itf.json' --n-traces=200 --max-steps=60 \
 *     --max-samples=200 --seed=1 --invariant=safety
 */
module blocks_long {
  import blocks.* from "../../spec/blocks"

  action longStep = {
    nondet k = KEYS.oneOf()
    nondet hs = VALUES.oneOf()
    nondet i = 0.to(MAX_PENDING - 1).oneOf()
    nondet id = packs.keys().oneOf()
    nondet roll = 1.to(12).oneOf()
    any {
      doReserve(k, hs),
      doWrite(i),
      doPublish(i),
      all { roll == 3, doFail(i) },
      doGetDangling(k),
      demote(id),
      evict(id),
      all { roll == 1, crashAndRestart },
      all { roll == 2, cleanRestart },
    }
  }
}
