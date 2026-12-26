@echo off
rem Run all frontend regression tests (zero npm dependencies, Node >= 20).
rem Usage: test-frontend.cmd [extra node --test args...]
setlocal
cd /d "%~dp0.."
node --test scripts\test_frontend_core.test.js scripts\test_frontend_app.test.js scripts\test_frontend_tauri_shim.test.js scripts\test_frontend_lobby.test.js scripts\test_frontend_join.test.js scripts\test_frontend_create.test.js scripts\test_frontend_room.test.js scripts\test_frontend_settings.test.js scripts\test_frontend_modsync.test.js scripts\test_frontend_ticket.test.js scripts\test_frontend_update.test.js scripts\test_frontend_links.test.js scripts\test_frontend_mobile_shim.test.js %*
exit /b %ERRORLEVEL%