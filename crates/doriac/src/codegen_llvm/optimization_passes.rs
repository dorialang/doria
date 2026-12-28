//! LLVM's `default<O3>` sequence, in two parts.
//!
//! LLVM names only whole sequences, and gives C no way to add a pass inside
//! one. `checked_loops` has to run after functions are inlined and simplified,
//! and before loops are vectorized and unrolled, which is where the sequence is
//! divided. The text is what `opt -passes='default<O3>' -print-pipeline-passes`
//! prints for LLVM 18.1, and a test holds the two parts to the whole.
//!
//! For AArch64 LLVM adds a pass that uses SVE instructions. Doria programs run
//! on every AArch64 processor and use none, so that pass is left out.

/// Inlines and simplifies.
pub(super) const SIMPLIFY: &str = "\
    annotation2metadata,\
    forceattrs,\
    inferattrs,\
    coro-early,\
    function<eager-inv>(\
      lower-expect,\
      simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;no-switch-range-to-icmp;no-switch-to-lookup;keep-loops;no-hoist-common-insts;no-sink-common-insts;speculate-blocks;simplify-cond-branch>,\
      sroa<modify-cfg>,\
      early-cse<>,\
      callsite-splitting\
    ),\
    openmp-opt,\
    ipsccp,\
    called-value-propagation,\
    globalopt,\
    function<eager-inv>(\
      mem2reg,\
      instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>,\
      simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;no-switch-to-lookup;keep-loops;no-hoist-common-insts;no-sink-common-insts;speculate-blocks;simplify-cond-branch>\
    ),\
    always-inline,\
    require<globals-aa>,\
    function(invalidate<aa>),\
    require<profile-summary>,\
    cgscc(\
      devirt<4>(\
        inline,\
        function-attrs<skip-non-recursive-function-attrs>,\
        argpromotion,\
        openmp-opt-cgscc,\
        function<eager-inv;no-rerun>(\
          sroa<modify-cfg>,\
          early-cse<memssa>,\
          speculative-execution<only-if-divergent-target>,\
          jump-threading,\
          correlated-propagation,\
          simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;no-switch-to-lookup;keep-loops;no-hoist-common-insts;no-sink-common-insts;speculate-blocks;simplify-cond-branch>,\
          instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>,\
          aggressive-instcombine,\
          libcalls-shrinkwrap,\
          tailcallelim,\
          simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;no-switch-to-lookup;keep-loops;no-hoist-common-insts;no-sink-common-insts;speculate-blocks;simplify-cond-branch>,\
          reassociate,\
          constraint-elimination,\
          loop-mssa(\
            loop-instsimplify,\
            loop-simplifycfg,\
            licm<no-allowspeculation>,\
            loop-rotate<header-duplication;no-prepare-for-lto>,\
            licm<allowspeculation>,\
            simple-loop-unswitch<nontrivial;trivial>\
          ),\
          simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;no-switch-to-lookup;keep-loops;no-hoist-common-insts;no-sink-common-insts;speculate-blocks;simplify-cond-branch>,\
          instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>,\
          loop(loop-idiom,indvars,loop-deletion,loop-unroll-full),\
          sroa<modify-cfg>,\
          vector-combine,\
          mldst-motion<no-split-footer-bb>,\
          gvn<>,\
          sccp,\
          bdce,\
          instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>,\
          jump-threading,\
          correlated-propagation,\
          adce,\
          memcpyopt,\
          dse,\
          move-auto-init,\
          loop-mssa(licm<allowspeculation>),\
          coro-elide,\
          simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;no-switch-to-lookup;keep-loops;hoist-common-insts;sink-common-insts;speculate-blocks;simplify-cond-branch>,\
          instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>\
        ),\
        function-attrs,\
        function(require<should-not-run-function-passes>),\
        coro-split\
      )\
    ),\
    deadargelim,\
    coro-cleanup,\
    globalopt\
";

/// Vectorizes and unrolls loops, and cleans up.
pub(super) const FINISH: &str = "\
    globaldce,\
    elim-avail-extern,\
    rpo-function-attrs,\
    recompute-globalsaa,\
    function<eager-inv>(\
      float2int,\
      lower-constant-intrinsics,\
      chr,\
      loop(loop-rotate<header-duplication;no-prepare-for-lto>,loop-deletion),\
      loop-distribute,\
      inject-tli-mappings,\
      loop-vectorize<no-interleave-forced-only;no-vectorize-forced-only;>,\
      infer-alignment,\
      loop-load-elim,\
      instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>,\
      simplifycfg<bonus-inst-threshold=1;forward-switch-cond;switch-range-to-icmp;switch-to-lookup;no-keep-loops;hoist-common-insts;sink-common-insts;speculate-blocks;simplify-cond-branch>,\
      slp-vectorizer,\
      vector-combine,\
      instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>,\
      loop-unroll<O3>,\
      transform-warning,\
      sroa<preserve-cfg>,\
      infer-alignment,\
      instcombine<max-iterations=1;no-use-loop-info;no-verify-fixpoint>,\
      loop-mssa(licm<allowspeculation>),\
      alignment-from-assumptions,\
      loop-sink,\
      instsimplify,\
      div-rem-pairs,\
      tailcallelim,\
      simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;no-switch-to-lookup;keep-loops;no-hoist-common-insts;no-sink-common-insts;speculate-blocks;simplify-cond-branch>\
    ),\
    globaldce,\
    constmerge,\
    cg-profile,\
    rel-lookup-table-converter,\
    function(annotation-remarks)\
";
