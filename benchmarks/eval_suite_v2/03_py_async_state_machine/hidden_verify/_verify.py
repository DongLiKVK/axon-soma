import asyncio, sys
from job_sm import AsyncJob

async def main():
    j1 = AsyncJob()
    async def ok():
        await asyncio.sleep(0.01)
        return 42
    assert await j1.run(ok(), timeout=1.0) == 42
    assert j1.state == "completed"
    try:
        j1.transition("running")
        sys.exit("expected ValueError on terminal transition")
    except ValueError:
        pass

    j2 = AsyncJob()
    async def slow():
        await asyncio.sleep(1.0)
    try:
        await j2.run(slow(), timeout=0.02)
        sys.exit("expected TimeoutError")
    except TimeoutError:
        pass
    assert j2.state == "cancelled"

    j3 = AsyncJob()
    async def boom():
        raise RuntimeError("boom")
    try:
        await j3.run(boom())
        sys.exit("expected RuntimeError")
    except RuntimeError:
        pass
    assert j3.state == "failed"

asyncio.run(main())
print("OK")
