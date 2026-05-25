import requests
import asyncio
import websockets
import json
import sys
import subprocess
import os
import signal

SERVER = "http://localhost:8000"
WS = "ws://localhost:8000/ws-connection"
tuns_processes_ids = {}  # {virtual_ip: pid}

def start_tun_daemon(my_ip: str, peer_ip: str, peer_port: int) -> int:
    binary = "./tun-core.exe" if os.name == "nt" else "./tun-core"

    cmd = ["sudo", binary, "--my-ip", my_ip, "--port", "54321",
           "--peer", f"{peer_ip}={peer_ip}:{peer_port}"]

    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True
    )
    print(f"[tun] Демон запущен (PID {proc.pid}): {my_ip} <-> {peer_ip}:{peer_port}")
    return proc.pid


def kill_daemon_process(pid: int):
    try:
        os.kill(pid, signal.SIGTERM)
        print(f"[tun] Демон PID {pid} остановлен")
    except ProcessLookupError:
        print(f"[tun] Демон PID {pid} уже не существует")
    except Exception as e:
        print(f"[tun] Ошибка при остановке PID {pid}: {e}")


def stop_all_daemons():
    for vip, pid in list(tuns_processes_ids.items()):
        kill_daemon_process(pid)
    tuns_processes_ids.clear()


def register(name: str) -> str:
    resp = requests.post(f"{SERVER}/connect", params={"name": name})
    data = resp.json()
    print(f"[+] {name} -> {data['virtual_ip']}")
    return data["virtual_ip"]


def connect_to(name: str, target: str):
    resp = requests.post(f"{SERVER}/connect-to", params={"name": name, "target": target})
    data = resp.json()
    print(f"[->] {name} -> {target}: {data}")


async def listen(name: str):
    my_ip = register(name)

    async with websockets.connect(WS) as ws:
        await ws.send(name)
        print(f"[~] {name} ({my_ip}) онлайн, жду уведомлений...")

        try:
            while True:
                msg = await ws.recv()
                data = json.loads(msg)
                print(f"\n[!] Входящий запрос от {data['name']}")
                print(f"    IP: {data['real_ip']}:{data['port']}")
                print(f"    Виртуальный IP: {data.get('virtual_ip', '?')}")

                pid = start_tun_daemon(
                    my_ip=my_ip,
                    peer_ip=data['real_ip'],
                    peer_port=data['port']
                )
                tuns_processes_ids[data.get('virtual_ip', data['name'])] = pid

        except websockets.ConnectionClosed:
            print(f"[-] Соединение закрыто")
        finally:
            stop_all_demons()


async def main():
    if len(sys.argv) < 2:
        print("Использование:")
        print("  python client.py register <name>")
        print("  python client.py listen <name>")
        print("  python client.py connect <name> <target>")
        return

    cmd = sys.argv[1]

    if cmd == "register":
        name = sys.argv[2]
        register(name)

    elif cmd == "listen":
        name = sys.argv[2]
        await listen(name)

    elif cmd == "connect":
        name = sys.argv[2]
        target = sys.argv[3]
        connect_to(name, target)

    else:
        print(f"Неизвестная команда: {cmd}")


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        print("\n[!] Выход...")
        stop_all_daemons()
