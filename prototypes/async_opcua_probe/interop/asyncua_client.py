"""Third-party OPC UA client (python-opcua/asyncua) used to validate async-opcua Server interop."""
import asyncio
import sys

from asyncua import Client, ua


class SubHandler:
    def __init__(self) -> None:
        self.values = []

    def datachange_notification(self, node, val, data) -> None:
        self.values.append(val)


async def find_child(node, name):
    for child in await node.get_children():
        bn = await child.read_browse_name()
        if bn.Name == name:
            return child
    raise RuntimeError(f"child {name} not found under {node}")


async def main(endpoint: str) -> None:
    client = Client(endpoint)
    await client.connect()
    try:
        objects = client.nodes.objects
        probe = await find_child(objects, "Probe")
        value = await find_child(probe, "Value")
        counter = await find_child(probe, "Counter")
        before = await value.read_value()
        await value.write_value(77.7, varianttype=ua.VariantType.Double)
        after = await value.read_value()
        assert abs(after - 77.7) < 1e-9, f"write/read mismatch: {after}"
        try:
            readonly = await find_child(probe, "ReadOnly")
            await readonly.write_value(1, varianttype=ua.VariantType.Int32)
            raise AssertionError("write to ReadOnly unexpectedly succeeded")
        except ua.UaStatusCodeError as exc:
            print(f"ASYNCUA_READONLY_REJECTED {exc}", flush=True)

        handler = SubHandler()
        sub = await client.create_subscription(100, handler)
        await sub.subscribe_data_change(counter)
        for _ in range(50):
            if len(handler.values) >= 2:
                break
            await asyncio.sleep(0.1)
        assert len(handler.values) >= 2, f"expected counter updates, got {handler.values}"
        print(
            f"ASYNCUA_CLIENT_OK value_before={before} value_after={after} counter_updates={handler.values[:3]}",
            flush=True,
        )
    finally:
        await client.disconnect()


if __name__ == "__main__":
    asyncio.run(main(sys.argv[1]))
