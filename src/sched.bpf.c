// SPDX-License-Identifier: GPL-2.0
//
// topochico sched_ext scheduler
//
// A topology-aware BPF scheduler that uses custom topology definitions
// to make SMT-aware, LLC-local scheduling decisions.

#include <vmlinux.h>

#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

char _license[] SEC("license") = "GPL";

#define MAX_CPUS 256
#define MAX_CCXS 64
#define SHARED_DSQ 0  // Use CCX 0 as shared/global DSQ

// Default time slice: 10ms in nanoseconds.
#define SCX_SLICE_DFL 10000000ULL

// sched_ext_ops flags.
#define SCX_OPS_KEEP_BUILTIN_IDLE (1ULL << 1)

extern s32 scx_bpf_create_dsq(u64 dsq_id, s32 node) __ksym;
extern void scx_bpf_dsq_insert(struct task_struct *p, u64 dsq_id, u64 slice,
                               u64 enq_flags) __ksym;
extern bool scx_bpf_dsq_move_to_local(u64 dsq_id) __ksym;
extern s32 scx_bpf_task_cpu(const struct task_struct *p) __ksym;
extern bool scx_bpf_test_and_clear_cpu_idle(s32 cpu) __ksym;
extern s32 scx_bpf_pick_idle_cpu(const struct cpumask *cpus_allowed,
                                 u64 flags) __ksym;
extern const struct cpumask *scx_bpf_get_idle_cpumask(void) __ksym;
extern void scx_bpf_put_idle_cpumask(const struct cpumask *mask) __ksym;
extern bool bpf_cpumask_test_cpu(u32 cpu, const struct cpumask *mask) __ksym;

// SMT sibling mapping: cpu_id -> sibling_cpu_id (-1 if no sibling).
struct {
  __uint(type, BPF_MAP_TYPE_ARRAY);
  __uint(max_entries, MAX_CPUS);
  __type(key, u32);
  __type(value, s32);
} cpu_smt_sibling SEC(".maps");

// CPU to CCX mapping: cpu_id -> ccx_id.
struct {
  __uint(type, BPF_MAP_TYPE_ARRAY);
  __uint(max_entries, MAX_CPUS);
  __type(key, u32);
  __type(value, u32);
} cpu_to_ccx SEC(".maps");

// CPU to NUMA mapping: cpu_id -> numa_id.
struct {
  __uint(type, BPF_MAP_TYPE_ARRAY);
  __uint(max_entries, MAX_CPUS);
  __type(key, u32);
  __type(value, u32);
} cpu_to_numa SEC(".maps");

// CCX cpumask: ccx_id -> bitmap of CPUs in that CCX.
//
// Using 4 x u64 = 256 bits to cover up to 256 CPUs.
struct ccx_mask {
  u64 bits[4];
};

struct {
  __uint(type, BPF_MAP_TYPE_ARRAY);
  __uint(max_entries, MAX_CCXS);
  __type(key, u32);
  __type(value, struct ccx_mask);
} ccx_cpumask SEC(".maps");

// Configuration maps (single-entry arrays for configuration values)
struct {
  __uint(type, BPF_MAP_TYPE_ARRAY);
  __uint(max_entries, 1);
  __type(key, u32);
  __type(value, u32);
} config_nr_ccxs SEC(".maps");

struct {
  __uint(type, BPF_MAP_TYPE_ARRAY);
  __uint(max_entries, 1);
  __type(key, u32);
  __type(value, u32);
} config_nr_cpus SEC(".maps");

// Helper to get nr_ccxs from config map.
static __always_inline u32 get_nr_ccxs(void) {
  u32 key = 0;
  u32 *val = bpf_map_lookup_elem(&config_nr_ccxs, &key);
  return val ? *val : 1; // Default to 1 if not set.
}

// Helper to get nr_cpus from config map.
static __always_inline u32 get_nr_cpus(void) {
  u32 key = 0;
  u32 *val = bpf_map_lookup_elem(&config_nr_cpus, &key);
  return val ? *val : 1; // Default to 1 if not set.
}

// Test if a CPU is set in our CCX bitmap.
static __always_inline bool ccx_mask_test_cpu(const struct ccx_mask *mask,
                                              u32 cpu) {
  if (cpu >= MAX_CPUS)
    return false;
  u32 word = cpu / 64;
  u32 bit = cpu % 64;
  return (mask->bits[word] & (1ULL << bit)) != 0;
}

// Check if both hyperthreads of a core are idle.
//
// Returns true if the core is "fully idle" (all SMT threads idle).
static __always_inline bool is_core_fully_idle(s32 cpu,
                                               const struct cpumask *idle) {
  u32 key = (u32)cpu;
  s32 *sibling_ptr;

  // Check if this CPU is idle.
  if (!bpf_cpumask_test_cpu(cpu, idle))
    return false;

  // Lookup sibling.
  sibling_ptr = bpf_map_lookup_elem(&cpu_smt_sibling, &key);
  if (!sibling_ptr)
    return true; // No sibling info, assume fully idle if this CPU is idle.

  if (*sibling_ptr < 0)
    return true; // No SMT sibling.

  // Check if sibling is also idle.
  return bpf_cpumask_test_cpu((u32)*sibling_ptr, idle);
}

// Two-pass scan to find idle CPU in CCX.
//
// Pass 1: Find fully-idle cores (both hyperthreads idle).
// Pass 2: Find any idle CPU (partially-idle OK).
static __always_inline s32 pick_idle_in_ccx(u32 ccx_id,
                                            const struct cpumask *idle,
                                            bool full_only) {
  struct ccx_mask *mask;
  u32 cpu;

  mask = bpf_map_lookup_elem(&ccx_cpumask, &ccx_id);
  if (!mask)
    return -1;

  // Pass 1: Find fully-idle cores.
  bpf_for(cpu, 0, MAX_CPUS) {
    if (!ccx_mask_test_cpu(mask, cpu))
      continue;

    if (!bpf_cpumask_test_cpu(cpu, idle))
      continue;

    // Check if core is fully idle (both hyperthreads).
    if (is_core_fully_idle(cpu, idle)) {
      if (scx_bpf_test_and_clear_cpu_idle(cpu))
        return cpu;
    }
  }

  if (full_only)
    return -1;

  // Pass 2: Find any idle CPU (partially-idle cores OK).
  bpf_for(cpu, 0, MAX_CPUS) {
    if (!ccx_mask_test_cpu(mask, cpu))
      continue;

    if (scx_bpf_test_and_clear_cpu_idle(cpu))
      return cpu;
  }

  return -1;
}

// init: Create per-CCX dispatch queues.
SEC("struct_ops.s/topo_init")
s32 BPF_PROG(topo_init) {
  u32 ccx;
  s32 err;
  u32 nr_ccxs = get_nr_ccxs();

  // Create per-CCX DSQs.
  bpf_for(ccx, 0, nr_ccxs) {
    err = scx_bpf_create_dsq((u64)ccx, -1);
    if (err)
      return err;
  }

  return 0;
}

// select_cpu: SMT-aware CPU selection with custom topology.
SEC("struct_ops/topo_select_cpu")
s32 BPF_PROG(topo_select_cpu, struct task_struct *p, s32 prev_cpu,
             u64 wake_flags) {
  const struct cpumask *idle;
  u32 *ccx_ptr;
  s32 *sibling_ptr;
  s32 cpu;
  u32 key;

  // PRIORITY 1: prev_cpu if idle.
  //
  // Best case: cache is hot, no migration needed.
  if (scx_bpf_test_and_clear_cpu_idle(prev_cpu))
    return prev_cpu;

  // PRIORITY 2: prev_cpu's SMT sibling.
  //
  // Shares L1/L2 cache with prev_cpu, accept SMT contention for locality.
  key = (u32)prev_cpu;
  sibling_ptr = bpf_map_lookup_elem(&cpu_smt_sibling, &key);
  if (sibling_ptr && *sibling_ptr >= 0) {
    if (scx_bpf_test_and_clear_cpu_idle(*sibling_ptr))
      return *sibling_ptr;
  }

  // Get CCX for prev_cpu.
  ccx_ptr = bpf_map_lookup_elem(&cpu_to_ccx, &key);
  if (!ccx_ptr)
    goto any_idle;

  // Get idle mask for batch checking.
  idle = scx_bpf_get_idle_cpumask();
  if (!idle)
    goto any_idle;

  // PRIORITY 3: Fully-idle core in CCX.
  //
  // Same LLC, no SMT contention.
  cpu = pick_idle_in_ccx(*ccx_ptr, idle, true);
  if (cpu >= 0) {
    scx_bpf_put_idle_cpumask(idle);
    return cpu;
  }

  // PRIORITY 4: Partially-idle core in CCX.
  //
  // Same LLC, accepts SMT contention for cache locality.
  cpu = pick_idle_in_ccx(*ccx_ptr, idle, false);
  if (cpu >= 0) {
    scx_bpf_put_idle_cpumask(idle);
    return cpu;
  }

  scx_bpf_put_idle_cpumask(idle);

any_idle:
  // PRIORITY 5: Any idle CPU outside CCX.
  //
  // Last resort - loses LLC locality.
  cpu = scx_bpf_pick_idle_cpu(p->cpus_ptr, 0);
  if (cpu >= 0)
    return cpu;

  // PRIORITY 6: No idle CPU.
  //
  // Return prev_cpu, task will be queued in DSQ
  return prev_cpu;
}

// enqueue: Dispatch task to its CCX-local DSQ.
SEC("struct_ops/topo_enqueue")
void BPF_PROG(topo_enqueue, struct task_struct *p, u64 enq_flags) {
  s32 cpu;
  u32 key;
  u32 *ccx_ptr;

  cpu = scx_bpf_task_cpu(p);
  key = (u32)cpu;

  // Lookup CCX for this CPU.
  ccx_ptr = bpf_map_lookup_elem(&cpu_to_ccx, &key);
  if (ccx_ptr) {
    // Dispatch to CCX-local DSQ (custom DSQ).
    scx_bpf_dsq_insert(p, (u64)*ccx_ptr, SCX_SLICE_DFL, enq_flags);
  } else {
    // Fallback to shared DSQ.
    scx_bpf_dsq_insert(p, SHARED_DSQ, SCX_SLICE_DFL, enq_flags);
  }
}

// dispatch: Pull work from CCX-local DSQ.
SEC("struct_ops/topo_dispatch")
void BPF_PROG(topo_dispatch, s32 cpu, struct task_struct *prev) {
  u32 key = (u32)cpu;
  u32 *ccx_ptr;

  // Lookup CCX for this CPU.
  ccx_ptr = bpf_map_lookup_elem(&cpu_to_ccx, &key);
  if (ccx_ptr) {
    // Try own CCX's DSQ first.
    if (scx_bpf_dsq_move_to_local((u64)*ccx_ptr))
      return;
  }

  // Fallback to shared DSQ (all CCXs share DSQ 0).
  scx_bpf_dsq_move_to_local(SHARED_DSQ);
}

SEC(".struct_ops.link")
struct sched_ext_ops topo_ops = {
    .select_cpu = (void *)topo_select_cpu,
    .enqueue = (void *)topo_enqueue,
    .dispatch = (void *)topo_dispatch,
    .init = (void *)topo_init,
    .flags = SCX_OPS_KEEP_BUILTIN_IDLE,
    .timeout_ms = 5000,
    .name = "topochico",
};
