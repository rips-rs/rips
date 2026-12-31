## **Protocol: Reconciling Policy and Calendar Timing**

### **1\. The Core Problem**

* **Policy Timing:** Policy events are driven by the contract's issue date. Premiums are due, reserves are valued, and lapses occur on policy anniversaries or monthly-versaries (e.g., the 15th of each month).  
* **Company Timing:** Financial reporting is driven by the calendar. The company needs a complete and accurate balance sheet and income statement on the last day of each month, quarter, and year.

A naive projection model that only "steps" from one month-end to the next will produce inaccurate results because it ignores the true timing of cash flows and liability changes.

### **2\. The Architectural Solution: A Two-Step Event-Driven Approach**

The system's event-driven projection engine is the key to solving this. Instead of thinking in discrete monthly steps, the engine processes a chronological stream of events. This allows us to handle both policy and calendar events in their correct order.

The core methodology is a two-step process within each calendar month:

Step 1: Process All Mid-Month Policy Events  
The projection engine advances day-by-day (or event-by-event) through the month. It processes all policy-specific events exactly when they occur.

* **Cash Transactions:** A premium paid on July 15th results in a transaction dated July 15th (e.g., Debit "Cash", Credit "Premium Income").  
* **Decrement Events:** A policy lapsing on its anniversary of July 20th is processed on July 20th.

Step 2: Perform Month-End Financial Close & Reconciliation  
When the projection clock reaches the calendar reporting date (e.g., July 31st), the engine triggers a MonthEnd event. This event initiates a series of specific accounting and valuation adjustments to create a consistent financial snapshot. These adjustments are not new cash flows, but accrual-based accounting entries.

### **3\. Key Reconciliation Techniques**

The following techniques are applied during the MonthEnd processing step to reconcile the policy-level values for financial reporting.

#### **a. Unearned Premium Reserve (UPR)**

This is the standard accounting solution for premium timing.

* **Problem:** A policy pays a $1,200 annual premium on July 15th. On July 31st, the company has received the cash, but has not "earned" the full $1,200 of revenue, as it still has to provide coverage for the next 11.5 months.  
* **Solution:** At month-end, the system calculates the portion of the premium that applies to the future.  
  1. **Premium Received:** On July 15th, a transaction is posted: Debit Cash $1200, Credit Premium Income $1200.  
  2. **UPR Calculation:** On July 31st, the system calculates that roughly 11.5/12 of the premium is unearned.  
  3. **UPR Adjustment:** A transaction is posted: Debit Premium Income $1100, Credit Unearned Premium Reserve (Liability) $1100.  
* **Result:** The income statement for July correctly shows only \~$100 of earned premium, and the balance sheet shows a new $1100 liability (the UPR). In the next month, a portion of the UPR is released back into income.

#### **b. Interpolation of Policy Values (Monthly Basis)**

Reserves and other policy values are calculated on policy monthaversaries and interpolated for calendar month-ends. This more granular approach produces a better result than interpolating over a full year.

* **Problem:** A policy's reserve needs to be reported for the July 31st financial statements. The policy's "monthaversary" is the 15th.  
* **Solution:** The system uses linear interpolation between monthly anchor points.  
  1. **Calculate Monthly Anchor Point Reserves:** When the policy crosses its monthaversary (e.g., on July 15th), the valuation logic calculates **two** values:  
     * The reserve for the start of the current policy month (July 15th): $1000.00. Let's call this V\_start.  
     * The expected reserve for the start of the next policy month (August 15th): $1008.00. Let's call this V\_end.  
       These two values are stored as the anchor points for the current policy month.  
  2. Interpolate at Month-End: When the MonthEnd event occurs on July 31st, the system retrieves the stored V\_start and V\_end. For the reporting date (16 days into the \~31 day policy month), the interpolated reserve would be:  
     V\_start \+ (V\_end \- V\_start) \* (16 / 31\) ≈ $1004.13  
  3. **Post Adjustment:** The system posts a transaction to adjust the reserve liability to this newly calculated interpolated value.

### **4\. Implementation in the RIPS Architecture**

This methodology fits perfectly into your planned architecture:

* **Projection Engine:** The engine's main loop will be a sophisticated event scheduler that processes a queue of time-stamped events (PolicyMonthaversary, PremiumDue, MonthEnd, etc.).  
* **Policy Trait:** The Policy trait will have functions that respond to these different events.  
  * handle\_premium\_due(date) would generate the cash transaction.  
  * handle\_policy\_monthaversary(date) would trigger the calculation of the V\_start and V\_end anchor points for the new policy month.  
  * calculate\_interpolated\_valuation(date) would use the stored anchor points to calculate the reserve value for any given date within the policy month.  
* **Transaction Processor:** The accounting-centric design is crucial. It ensures that all these adjustments (UPR, interpolation) are recorded as immutable, auditable transactions, providing a clear trail from the raw policy events to the final financial statements.

By adopting this protocol, your system can accurately model the underlying reality of the insurance policies while still producing the calendar-based financial reports that are required for business operations, all within a single, consistent, and auditable framework.