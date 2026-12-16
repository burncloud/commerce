//! Select only the authorized account and complete cohorts inside the half-open window.
pub(super) const QUERY: &str = r"WITH latest AS (
    SELECT DISTINCT ON (request) account,request,trace,channel,upstream_model,quote,registered_ms
    FROM relay_attempts WHERE account=$1 ORDER BY request,ordinal DESC
), cohort AS (
    SELECT * FROM latest WHERE registered_ms >= $2 AND registered_ms < $3
)
SELECT a.request,a.trace::text,a.channel,a.upstream_model,a.quote,a.registered_ms,
       v.id AS version, o.id AS official, v.discount AS discount,
       (a.quote::jsonb->>'at')::bigint AS service_ms,
       r.status,r.local_rejection,(a.trace=t.trace) AS last_attempt,h.state,
       u.input_tokens,u.cached_input_tokens,u.output_tokens,fees.revenue,
       (d.trace IS NOT NULL AND h.currency='usd' AND a.registered_ms >= $2 AND a.registered_ms < $3
        AND v.id IS NOT NULL AND o.id IS NOT NULL AND v.cost_currency='USD'
        AND a.quote::jsonb->'selling'=jsonb_build_array(v.input_minor,v.cached_input_minor,v.output_minor)
        AND a.quote::jsonb->'cost'=jsonb_build_array(v.cost_input_minor,v.cost_cached_input_minor,v.cost_output_minor)
        AND d.accepted=coalesce(final.status BETWEEN 200 AND 299,false)
        AND d.rejected_status IS NOT DISTINCT FROM (CASE WHEN final.status>=300 THEN final.status END)
        AND h.state IN ('settled','released')
        AND (h.state='settled' OR (fees.revenue='0' AND c.resolved_amount IS NULL))
        AND (c.resolved_amount IS NULL OR (c.resolved_currency='usd' AND c.resolved_amount::text=fees.revenue))
        AND fees.bases <= 1
        AND (h.state<>'settled' OR (b.id IS NOT NULL
          AND b.selling_input_currency='usd' AND b.selling_cached_input_currency='usd' AND b.selling_output_currency='usd'
          AND b.cost_input_currency='usd' AND b.cost_cached_input_currency='usd' AND b.cost_output_currency='usd'
          AND t.quote::jsonb=jsonb_build_object('channel',b.channel,'model',b.model,'price',b.price_version,
            'customer',b.customer,'at',b.at,'amount',NULL,
            'cost',jsonb_build_array(b.cost_input,b.cost_cached_input,b.cost_output),
            'selling',jsonb_build_array(b.selling_input,b.selling_cached_input,b.selling_output)))))
         AS coherent
FROM cohort t
JOIN relay_attempts a ON a.account=t.account AND a.request=t.request
JOIN holds h ON h.account=t.account AND h.request=t.request
LEFT JOIN relay_attempt_responses r ON r.trace=a.trace
LEFT JOIN relay_attempt_responses final ON final.trace=t.trace
LEFT JOIN relay_dispatches d ON d.trace=t.trace AND d.account=t.account AND d.request=t.request
    AND d.hold_token=h.hold_token AND d.channel=t.channel AND d.upstream_model=t.upstream_model
    AND d.quote=t.quote
LEFT JOIN relay_console_usage u ON t.trace=a.trace AND t.account=u.account AND t.request=u.request
JOIN LATERAL (
    SELECT coalesce(sum(CASE
           WHEN e.account_kind='held' AND e.direction='debit' THEN e.amount::numeric
           WHEN e.account_kind='available' AND e.direction='credit' THEN -e.amount::numeric
           ELSE 0 END),0)::text AS revenue,min(e.basis_id) AS price,count(DISTINCT e.basis_id) AS bases
    FROM entries e WHERE e.account_id=$1 AND e.entry_key=h.hold_key AND e.currency=h.currency
        AND e.reference_kind='request' AND e.reference=h.request
) fees ON TRUE
LEFT JOIN hold_settlement_contexts c ON h.account=c.account AND h.request=c.request
LEFT JOIN settlement_bases b ON b.id=coalesce(fees.price,c.basis_id)
LEFT JOIN selling_price_versions v ON v.id=a.quote::jsonb->>'price'
  AND v.model=a.quote::jsonb->>'model' AND v.channel=a.channel
  AND v.effective_at <= (a.quote::jsonb->>'at')::bigint AND v.input_currency='USD'
LEFT JOIN official_price_versions o ON o.id=v.official AND o.model=v.model
  AND o.input_currency='USD' AND o.effective_at<=v.effective_at
  AND (v.discount='pricing:no-discount' OR EXISTS (
    SELECT 1 FROM discount_versions d WHERE d.id=v.discount AND d.channel=v.channel
      AND d.effective_at<=v.effective_at AND (d.scope_kind='channel' OR d.scope_model=v.model)))
ORDER BY a.ordinal LIMIT 4097
";
