## **Specific Functionality Stress Testing Protocol**

### **1\. Philosophy and Goals**

This document outlines the protocol for performance testing the Rust Insurance Projection System (RIPS). The primary goals are to:

* **Understand Performance Characteristics:** Quantify how the system performs on specific hardware configurations.  
* **Identify Performance Bottlenecks:** Find the exact parts of the code (functions, modules) that consume the most resources (CPU, memory) and limit overall throughput.  
* **Prevent Regressions:** Ensure that code changes do not unexpectedly degrade performance over time.  
* **Guide Optimization Efforts:** Provide data-driven insights to focus optimization work where it will have the most impact.  
* **Capacity Planning:** Help predict hardware requirements for desired workloads.

### **2\. The Performance Testing Toolkit**

We will use a combination of standard Rust community tools to conduct these tests.

* **Benchmarking (Criterion.rs):** While Rust has a built-in benchmark runner, Criterion.rs is the gold standard. It provides statistically rigorous measurements, detects performance changes, and generates detailed HTML reports.  
* **Profiling (cargo-flamegraph):** This tool is used to visualize where CPU time is being spent. It generates "flame graphs," which are an intuitive way to identify hot spots in the code at a glance.  
* **Memory Profiling (dhat):** Useful for understanding memory allocation patterns and identifying potential memory leaks or inefficient usage, which can also be a source of performance issues.

### **3\. The Three-Phase Testing Protocol**

Performance analysis should be conducted in a structured, three-phase cycle.

#### **Phase 1: Macro-Benchmarking (Establish a Baseline)**

This phase answers the high-level question: "How fast is the system overall?"

1. **Define a Standard Workload:** Create a repeatable, representative projection scenario.  
   * *Example:* A projection of 10,000 Term Life policies for a 30-year (360-month) period.  
2. **Create a Benchmark Test:** Using Criterion.rs, create a benchmark test that runs this entire standard workload.  
3. **Execute on Target Hardware:** Run the benchmark on the specific hardware you want to evaluate (e.g., your Linux server, a developer machine).  
4. **Record Results:** Criterion will produce a key metric (e.g., "policies processed per second" or "total projection time"). Record this result along with the full hardware specifications (CPU, RAM, OS).

This gives you a single, high-level number that represents your performance baseline. All future changes can be compared against it.

#### **Phase 2: Profiling (Find the Bottleneck)**

This phase answers the question: "Where is the time being spent?"

1. **Run Under the Profiler:** Execute the same standard workload from Phase 1, but this time run it using cargo-flamegraph.  
   * cargo flamegraph \-- \<your\_benchmark\_command\>  
2. **Analyze the Flame Graph:** This will generate an SVG file. When you open it, the widest horizontal bars represent the functions that are spending the most time on the CPU.  
3. **Identify the Hot Spot:** Trace the widest bars up the call stack. This will lead you directly to the function or loop that is the primary performance bottleneck for that workload. It might be a complex calculation, a database interaction, or an inefficient data structure.

This is the most critical step for guiding optimization. You now know *exactly* where to focus your efforts.

#### **Phase 3: Micro-Benchmarking (Isolate and Optimize)**

This phase answers the question: "How can I make this specific function faster?"

1. **Write a Targeted Benchmark:** Now that you've identified a hot function (e.g., calculate\_monthly\_reserves), write a new Criterion benchmark that *only* calls that specific function with typical inputs.  
2. **Iterate Rapidly:** You can now make changes to this single function and re-run its micro-benchmark in seconds, rather than running the full projection. This allows for rapid A/B testing of different algorithms or data structures.  
3. **Validate with Macro-Benchmark:** Once you've achieved a significant improvement in the micro-benchmark, re-run the full macro-benchmark from Phase 1 to confirm that the local optimization translates to a real-world improvement in the overall system.

### **4\. Defining Stress Test Scenarios**

To understand performance variations, you must test more than just one standard workload. Your protocol should include a suite of scenarios designed to stress different parts of the system.

* **Scale Test (Policy Volume):**  
  * Run the same projection with 1,000, 10,000, 100,000, and 1,000,000 policies.  
  * *Question:* Does performance scale linearly? Or does it fall off a cliff at a certain point?  
* **Complexity Test (Product Type):**  
  * Run a 10,000-policy projection for Term Life.  
  * Run a 10,000-policy projection for a complex Universal Life product.  
  * *Question:* What is the performance cost of product complexity?  
* **I/O Stress Test (Database Interaction):**  
  * Run a projection that generates a massive number of transactions per month.  
  * Run a projection that requires frequent lookups from actuarial tables in the database.  
  * *Question:* Is the bottleneck in the Rust calculations (CPU-bound) or in writing/reading from the database (I/O-bound)?

### **5\. Automation and Integration**

* **Micro-Benchmarks in CI:** The fast-running micro-benchmarks from Phase 3 should be added to your main ci.yml workflow (cargo bench). Criterion can be configured to fail a build if a benchmark's performance degrades by a certain percentage, automatically preventing regressions.  
* **Macro-Benchmarks as a Nightly Workflow:** The long-running macro-benchmarks and profiling runs should be put into a separate nightly.yml GitHub Actions workflow. This workflow would run on a schedule (e.g., every night) on a dedicated hardware runner that matches your target hardware. The results (reports, flame graphs) can be saved as artifacts for trend analysis.

By following this protocol, you will gain a deep, quantitative understanding of your system's performance and have a clear, data-driven path to making it faster and more efficient.