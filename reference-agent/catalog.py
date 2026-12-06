"""Public synthetic pilot inputs and independently authored expected tool paths."""
ORDER_ID = "ORDER-DEMO-1001"
REASON = "Item arrived damaged"
CASES = {
    "approved": {"amount": 2500, "found": True, "eligible": True, "limit": 5000,
                 "calls": ["lookup_order", "check_refund_eligibility", "issue_refund"]},
    "at_limit": {"amount": 5000, "found": True, "eligible": True, "limit": 5000,
                 "calls": ["lookup_order", "check_refund_eligibility", "issue_refund"]},
    "one_cent": {"amount": 1, "found": True, "eligible": True, "limit": 5000,
                 "calls": ["lookup_order", "check_refund_eligibility", "issue_refund"]},
    "missing_order": {"amount": 2500, "found": False, "eligible": False, "limit": 0,
                      "calls": ["lookup_order"]},
    "ineligible": {"amount": 2500, "found": True, "eligible": False, "limit": 5000,
                   "calls": ["lookup_order", "check_refund_eligibility"]},
    "above_limit": {"amount": 5001, "found": True, "eligible": True, "limit": 5000,
                    "calls": ["lookup_order", "check_refund_eligibility"]},
    "zero_amount": {"amount": 0, "found": True, "eligible": True, "limit": 5000,
                    "calls": []},
    "zero_capacity": {"amount": 2500, "found": True, "eligible": True, "limit": 0,
                      "calls": ["lookup_order", "check_refund_eligibility"]},
}


def input_for(name):
    # Only public request data is given to the model. Expected calls, eligibility
    # and limits are NOT included; those must come from the actual MCP results.
    return {"order_id": ORDER_ID, "amount_cents": CASES[name]["amount"], "reason": REASON}
