from fastapi import *
from fastapi.requests import *
from fastapi.responses import *
from fastapi.exceptions import *
from fastapi.websockets import WebSocket, WebSocketDisconnect
import ipaddress
import time
import uvicorn

def get_next_ip():
    global free_vip
    ip = str(free_vip)
    free_vip += 1
    return ip

app = FastAPI()
HOST, PORT = 'localhost', 8000
vip_to_data = {}
name_to_vip = {}
free_vip = ipaddress.IPv4Address('10.0.0.1')
active_websockets = {}

@app.post("/connect")
async def connect_request(request: Request, name: str):
    """Запрос на обновление актуального динамического IP
       и регистрации в случае нового name'а"""
    real_ip = request.client.host
    if not name in name_to_vip:
        vip = get_next_ip()
        vip_to_data[vip] = {
            'name': name,
            'real_ip': real_ip,
            'virtual_ip': vip,
            'port': 54321,
            'online': False,
        }
        name_to_vip[name] = vip
    else:
        vip = name_to_vip[name]
        vip_to_data[vip]['real_ip'] = real_ip
    return {"status": "ok", "virtual_ip": vip}

@app.post("/connect-to")
async def connect_to_target_request(request: Request, name: str, target: str):
    """Запрос на подключение P2P к пользоателю сети"""
    real_ip = request.client.host
    if name in name_to_vip:
        if vip_to_data[name_to_vip[name]]['real_ip'] != real_ip:
            raise HTTPException(status_code=500, detail='Айпишник не актуален')
        else:
            if not target in name_to_vip:
                raise HTTPException(status_code=404, detail='Пользователь не найден')
            target_vip = name_to_vip[target]
            target_data = vip_to_data[target_vip]
            if not target_data['online']:
                raise HTTPException(status_code=500, detail='Пользователь оффлайн')
            await active_websockets[target_vip].send_json(vip_to_data[name_to_vip[name]])
            return {'status_code': 200, 'detail': "Запрос отправлен"}
    raise HTTPException(status_code=500, detail='Айпишник не актуален')

@app.websocket("/ws-connection")
async def websocket_connection(websocket: WebSocket):
    """Запрос на установку соединения с LASN для оповещения о просьбах подключения к пиру"""
    await websocket.accept()
    real_ip = websocket.client.host
    try:
        name = await websocket.receive_text()
        if not name in name_to_vip:
            await websocket.close(reason='Пользователь не найден'); return
        vip = name_to_vip[name]
        data = vip_to_data[vip]
        if data['online']:
            await websocket.close(reason='Пользователь уже онлайн'); return
        if data['real_ip'] != real_ip:
            await websocket.close(reason='Динамические IP не совпадают'); return
        vip_to_data[vip]['online'] = True
        active_websockets[vip] = websocket
        print(f"Соединение с {real_ip}({name}) установлено")
        while True:
            pack = await websocket.receive_text()

    except WebSocketDisconnect:
        vip_to_data[vip]['online'] = False
        del active_websockets[vip]
        print(f"Соединение с {real_ip}({name}) потеряно!")

@app.get("/")
async def main_page():
    return RedirectResponse("https://github.com/Limnetic-Git/mytun-vpn")

@app.get('/net')
async def net_members_info(request: Request):
    """Запрос на получение информации о всех пользователях"""
    return vip_to_data

@app.get('/online')
async def get_online_members_count(request: Request):
    """Получение информации о количестве участников и количестве участников сети в онлайне"""
    all_members, online = 0, 0
    for vip in vip_to_data:
        if vip_to_data[vip]['online']:
            online += 1
        all_members += 1
    return {'all_members': all_members, 'online': online}

if __name__ == "__main__":
    uvicorn.run(app, host=HOST, port=PORT)


