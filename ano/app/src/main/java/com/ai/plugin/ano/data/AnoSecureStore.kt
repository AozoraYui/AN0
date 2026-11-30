package com.ai.plugin.ano.data

import android.content.Context
import androidx.core.content.edit
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey

class AnoSecureStore(context: Context) {
    private val preferences = EncryptedSharedPreferences.create(
        context,
        "ano_secure_state",
        MasterKey.Builder(context)
            .setKeyScheme(MasterKey.KeyScheme.AES256_GCM)
            .build(),
        EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
        EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM
    )

    fun getLargeText(): Boolean = preferences.getBoolean("large_text", false)

    fun saveLargeText(enabled: Boolean) { preferences.edit { putBoolean("large_text", enabled) } }

    fun getServerUrl(): String = preferences.getString(KEY_SERVER_URL, "") ?: ""

    fun getServerAccessCode(): String = preferences.getString(KEY_SERVER_ACCESS_CODE, "") ?: ""

    fun saveServer(url: String, accessCode: String) {
        preferences.edit {
            putString(KEY_SERVER_URL, url)
            putString(KEY_SERVER_ACCESS_CODE, accessCode)
        }
    }

    fun getSessionToken(): String = preferences.getString(KEY_SESSION_TOKEN, "") ?: ""

    fun saveSession(result: AnoAuthResult) {
        preferences.edit(commit = true) {
            putString(KEY_SESSION_TOKEN, result.session.token)
            putString(KEY_ACCOUNT_ID, result.account.id)
            putString(KEY_USERNAME, result.account.username)
            putString(KEY_QQ_USER_ID, result.account.qqUserId)
            putString(KEY_ACCOUNT_ROLE, result.account.role)
        }
    }

    fun getSavedAccount(): AnoAccount? {
        val id = preferences.getString(KEY_ACCOUNT_ID, null) ?: return null
        val username = preferences.getString(KEY_USERNAME, null) ?: return null
        return AnoAccount(
            id, username, preferences.getString(KEY_QQ_USER_ID, null),
            preferences.getString(KEY_ACCOUNT_ROLE, "user") ?: "user"
        )
    }

    fun updateAccount(account: AnoAccount) {
        preferences.edit {
            putString(KEY_ACCOUNT_ID, account.id)
            putString(KEY_USERNAME, account.username)
            putString(KEY_QQ_USER_ID, account.qqUserId)
            putString(KEY_ACCOUNT_ROLE, account.role)
        }
    }

    fun clearSession() {
        preferences.edit {
            remove(KEY_SESSION_TOKEN)
            remove(KEY_ACCOUNT_ID)
            remove(KEY_USERNAME)
            remove(KEY_QQ_USER_ID)
            remove(KEY_ACCOUNT_ROLE)
        }
    }

    fun clearAll() {
        preferences.edit { clear() }
    }

    private companion object {
        const val KEY_SERVER_URL = "server_url"
        const val KEY_SERVER_ACCESS_CODE = "server_access_code"
        const val KEY_SESSION_TOKEN = "session_token"
        const val KEY_ACCOUNT_ID = "account_id"
        const val KEY_USERNAME = "username"
        const val KEY_QQ_USER_ID = "qq_user_id"
        const val KEY_ACCOUNT_ROLE = "account_role"
    }
}
