--!strict
-- Pass `preamble` to maki.interpreter.run to add Python's await gather(...).
-- Its results stay in call order. Each failed tool returns a string starting
-- with `error_prefix`, the same marker as a failed child in batch.
local ERROR_PREFIX = "[ERROR] "

-- `asyncio.gather` cancels its siblings the moment one call raises, throwing away
-- results the model already paid for, so `gather` awaits each call in its own
-- `try` instead. Awaiting one at a time is still concurrent: every call was made
-- before the first await, so they all sit pending and the host dispatches them in
-- one batch. Tasks look like the obvious fix, but monty 0.0.21 fails the whole
-- gather on an external call error rather than raising inside the awaiting task,
-- and a coroutine wrapper is lazy, so a call handed over that way would run alone.
-- Only `RuntimeError` is caught, the shape a failed tool call arrives in; a
-- TypeError from the script itself must still stop the run.
local PREAMBLE = ([[
async def gather(*calls):
    if len(calls) == 1 and isinstance(calls[0], list):
        calls = calls[0]
    results = []
    for c in calls:
        try:
            results.append(await c)
        except RuntimeError as e:
            results.append('%s' + str(e))
    return results
]]):format(ERROR_PREFIX)

return { preamble = PREAMBLE, error_prefix = ERROR_PREFIX }
