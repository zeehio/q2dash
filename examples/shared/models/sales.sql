SELECT week, region, category, revenue, order_id
FROM fct_orders
WHERE ({{params.region}} = 'all' OR region = {{params.region}})
