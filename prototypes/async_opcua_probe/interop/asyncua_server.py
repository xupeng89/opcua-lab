"""Third-party OPC UA server (python-opcua/asyncua) used to validate async-opcua Client interop."""
import asyncio
import sys

from asyncua import Server, ua


async def main() -> None:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 48420
    endpoint = f"opc.tcp://127.0.0.1:{port}/"
    server = Server()
    await server.init()
    server.set_endpoint(endpoint)
    server.set_server_name("asyncua Interop Server")
    idx = await server.register_namespace("urn:asyncua:interop")
    objects = server.nodes.objects
    partner = await objects.add_object(idx, "Partner")
    value = await partner.add_variable(
        idx, "Value", 12.5, varianttype=ua.VariantType.Double
    )
    await value.set_writable()
    counter = await partner.add_variable(
        idx, "Counter", 3, varianttype=ua.VariantType.Int32
    )
    async with server:
        print(f"ASYNCUA_SERVER_READY {endpoint}", flush=True)
        n = 0
        while True:
            await asyncio.sleep(0.2)
            n += 1
            await counter.write_value(n, varianttype=ua.VariantType.Int32)


if __name__ == "__main__":
    asyncio.run(main())
