#!/usr/bin/env python3
"""OPC UA 互操作性检查：用第三方 asyncua 栈与 opcua-lab 双向交互。

用法：
    interop_asyncua.py client <endpoint>            # asyncua 客户端连我们的 Server
    interop_asyncua.py server <endpoint>            # asyncua 作为 Server，等我们的 Client

server 模式初始化完成后写 INTEROP_READY_FILE（若设置），并持续更新 Temperature，
供我们的客户端订阅验证。客户端成功时输出 CLIENT_OK。
"""

import asyncio
import os
import sys

from asyncua import Client, Server, ua

NAMESPACE_URI = "urn:dtsp:opcua:lab"


async def find_child(parent, namespace_index, name):
    for child in await parent.get_children():
        browse_name = await child.read_browse_name()
        if browse_name.NamespaceIndex == namespace_index and browse_name.Name == name:
            return child
    raise RuntimeError(f"未找到节点 {namespace_index}:{name}")


class ChangeHandler:
    def __init__(self):
        self.changed = asyncio.Event()

    def datachange_notification(self, node, value, data):
        self.changed.set()


async def run_client(endpoint):
    async with Client(url=endpoint) as client:
        namespace_index = await client.get_namespace_index(NAMESPACE_URI)
        process = await find_child(client.nodes.objects, namespace_index, "Process")
        temperature = await find_child(process, namespace_index, "Temperature")
        pressure = await find_child(process, namespace_index, "Pressure")
        print(
            f"BROWSE_OK ns={namespace_index} "
            f"points={await temperature.read_browse_name()} "
            f"{await pressure.read_browse_name()}"
        )

        initial = await temperature.read_value()
        print(f"READ {initial}")

        await temperature.write_value(
            ua.DataValue(ua.Variant(30.5, ua.VariantType.Double))
        )
        written = await temperature.read_value()
        if abs(float(written) - 30.5) > 1e-6:
            raise RuntimeError(f"写入后回读不一致: {written}")
        print(f"WRITE_OK {written}")

        handler = ChangeHandler()
        subscription = await client.create_subscription(100, handler)
        await subscription.subscribe_data_change(temperature)
        try:
            await asyncio.wait_for(handler.changed.wait(), timeout=5)
        finally:
            await subscription.delete()
        print("SUBSCRIBE_OK")

    print("CLIENT_OK")


async def run_server(endpoint):
    server = Server()
    await server.init()
    server.set_endpoint(endpoint)
    namespace_index = await server.register_namespace(NAMESPACE_URI)

    process = await server.nodes.objects.add_object(
        ua.NodeId("Process", namespace_index),
        ua.QualifiedName("Process", namespace_index),
    )
    temperature = await process.add_variable(
        ua.NodeId("Temperature", namespace_index),
        ua.QualifiedName("Temperature", namespace_index),
        25.0,
        ua.VariantType.Double,
    )
    await temperature.set_writable()
    pressure = await process.add_variable(
        ua.NodeId("Pressure", namespace_index),
        ua.QualifiedName("Pressure", namespace_index),
        1.2,
        ua.VariantType.Double,
    )
    await pressure.set_writable()

    async with server:
        ready_file = os.environ.get("INTEROP_READY_FILE")
        if ready_file:
            with open(ready_file, "w", encoding="utf-8") as handle:
                handle.write("ready")
        print("SERVER_READY", flush=True)

        value = 25.0
        while True:
            value = value + 0.5 if value < 100.0 else 25.0
            await temperature.write_value(
                ua.DataValue(ua.Variant(value, ua.VariantType.Double))
            )
            await asyncio.sleep(0.1)


def main():
    if len(sys.argv) != 3 or sys.argv[1] not in {"client", "server"}:
        print("用法: interop_asyncua.py client|server <endpoint>", file=sys.stderr)
        return 2

    mode, endpoint = sys.argv[1], sys.argv[2]
    asyncio.run(run_client(endpoint) if mode == "client" else run_server(endpoint))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
