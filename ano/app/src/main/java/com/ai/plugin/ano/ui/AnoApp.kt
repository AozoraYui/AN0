package com.ai.plugin.ano.ui

import android.graphics.BitmapFactory
import android.os.SystemClock
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.outlined.AccountCircle
import androidx.compose.material.icons.outlined.AddPhotoAlternate
import androidx.compose.material.icons.outlined.AutoAwesome
import androidx.compose.material.icons.outlined.ChevronRight
import androidx.compose.material.icons.outlined.ChatBubbleOutline
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.Cloud
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.Key
import androidx.compose.material.icons.outlined.Link
import androidx.compose.material.icons.outlined.LinkOff
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.Lock
import androidx.compose.material.icons.outlined.MoreVert
import androidx.compose.material.icons.automirrored.outlined.Logout
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Security
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material.icons.outlined.Smartphone
import androidx.compose.material.icons.outlined.StopCircle
import androidx.compose.material.icons.outlined.Visibility
import androidx.compose.material.icons.outlined.VisibilityOff
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.delay
import com.ai.plugin.ano.BuildConfig
import com.ai.plugin.ano.data.ChatImage
import com.ai.plugin.ano.data.ChatItem
import com.ai.plugin.ano.data.ChatRole
import com.ai.plugin.ano.data.ConnectionState
import com.ai.plugin.ano.ui.theme.AnoTheme
import java.util.Locale

@Composable
fun AnoApp(viewModel: AnoViewModel) {
    val state by viewModel.state.collectAsStateWithLifecycle()
    BackHandler(enabled = state.screen in setOf(AnoScreen.Mine, AnoScreen.Binding) ||
        state.screen == AnoScreen.Setup && state.serverUrl.isNotBlank()) {
        when (state.screen) {
            AnoScreen.Binding -> viewModel.openMine()
            AnoScreen.Setup -> viewModel.leaveSetup()
            else -> viewModel.openChat()
        }
    }
    AnoTheme {
        Surface(modifier = Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
            when (state.screen) {
                AnoScreen.Setup -> SetupScreen(state, viewModel)
                AnoScreen.Login -> LoginScreen(state, viewModel)
                AnoScreen.Chat -> ChatScreen(state, viewModel)
                AnoScreen.Mine -> MineScreen(state, viewModel)
                AnoScreen.Binding -> BindingScreen(state, viewModel)
            }
        }
    }
}

@Composable
private fun SetupScreen(state: AnoUiState, viewModel: AnoViewModel) {
    var serverUrl by rememberSaveable(state.serverUrl) { mutableStateOf(state.serverUrl) }
    var accessCode by remember { mutableStateOf("") }
    var showCode by rememberSaveable { mutableStateOf(false) }
    val scrollState = rememberScrollState()

    OnboardingScaffold {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(scrollState)
                .padding(horizontal = 24.dp),
            verticalArrangement = Arrangement.Center
        ) {
            AnoMark()
            Spacer(Modifier.height(22.dp))
            Text("连接你的 AI", style = MaterialTheme.typography.headlineMedium)
            Spacer(Modifier.height(8.dp))
            Text(
                "先填写 AI-Plugin 的 WebSocket 地址和服务器接入码。接入码只保存在本机的加密存储中。",
                style = MaterialTheme.typography.bodyLarge,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
            Spacer(Modifier.height(26.dp))
            OutlinedTextField(
                value = serverUrl,
                onValueChange = { serverUrl = it },
                modifier = Modifier.fillMaxWidth(),
                label = { Text("服务器地址") },
                placeholder = { Text("wss://example.com/ai-plugin/mobile") },
                singleLine = true,
                leadingIcon = { Icon(Icons.Outlined.Cloud, contentDescription = null) },
                supportingText = { Text("默认路径 /ai-plugin/mobile；远程连接请使用 WSS") }
            )
            Spacer(Modifier.height(10.dp))
            OutlinedTextField(
                value = accessCode,
                onValueChange = { accessCode = it },
                modifier = Modifier.fillMaxWidth(),
                label = { Text("服务器接入码") },
                placeholder = { Text(if (state.serverUrl.isBlank()) "控制台输出的 43 位接入码" else "留空沿用已保存接入码") },
                singleLine = true,
                leadingIcon = { Icon(Icons.Outlined.Key, contentDescription = null) },
                trailingIcon = {
                    IconButton(onClick = { showCode = !showCode }) {
                        Icon(
                            imageVector = if (showCode) Icons.Outlined.VisibilityOff else Icons.Outlined.Visibility,
                            contentDescription = if (showCode) "隐藏接入码" else "显示接入码"
                        )
                    }
                },
                visualTransformation = if (showCode) VisualTransformation.None else PasswordVisualTransformation(),
                supportingText = { Text("不要把接入码放入 URL，也不要分享给其他人") }
            )
            Spacer(Modifier.height(20.dp))
            Button(
                onClick = { viewModel.saveServerAndConnect(serverUrl, accessCode) },
                modifier = Modifier.fillMaxWidth(),
                enabled = !state.isBusy
            ) {
                if (state.isBusy) {
                    CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                    Spacer(Modifier.width(8.dp))
                }
                Text("连接服务器")
            }
            if (state.serverUrl.isNotBlank()) {
                TextButton(onClick = viewModel::leaveSetup, modifier = Modifier.align(Alignment.CenterHorizontally)) {
                    Text("返回已有连接")
                }
            }
            NoticeText(state.notice)
            Spacer(Modifier.height(28.dp))
            SecurityNote()
        }
    }
}

@Composable
private fun LoginScreen(state: AnoUiState, viewModel: AnoViewModel) {
    var username by rememberSaveable { mutableStateOf("") }
    var password by remember(state.authMode) { mutableStateOf("") }
    var confirmPassword by remember(state.authMode) { mutableStateOf("") }
    var recoveryCode by remember(state.authMode) { mutableStateOf("") }
    var showPassword by rememberSaveable { mutableStateOf(false) }
    val register = state.authMode == AuthMode.Register
    val resetPassword = state.authMode == AuthMode.PasswordReset

    OnboardingScaffold {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 24.dp),
            verticalArrangement = Arrangement.Center
        ) {
            AnoMark(compact = true)
            Spacer(Modifier.height(20.dp))
            Text(if (resetPassword) "找回密码" else if (register) "创建 ANO 账号" else "登录 ANO", style = MaterialTheme.typography.headlineMedium)
            Spacer(Modifier.height(8.dp))
            Text(
                text = state.serverUrl.ifBlank { "尚未设置服务器" },
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
            Spacer(Modifier.height(22.dp))
            ConnectionBadge(state.connectionState)
            Spacer(Modifier.height(18.dp))
            OutlinedTextField(
                value = username,
                onValueChange = { username = it },
                modifier = Modifier.fillMaxWidth(),
                label = { Text("用户名") },
                placeholder = { Text("3-32 位字母、数字或 ._-") },
                singleLine = true,
                leadingIcon = { Icon(Icons.Outlined.AccountCircle, contentDescription = null) },
                enabled = !state.isBusy
            )
            if (resetPassword) {
                Spacer(Modifier.height(10.dp))
                OutlinedTextField(
                    value = recoveryCode,
                    onValueChange = { recoveryCode = it.filterNot(Char::isWhitespace) },
                    modifier = Modifier.fillMaxWidth(),
                    label = { Text("一次性恢复码") },
                    singleLine = true,
                    leadingIcon = { Icon(Icons.Outlined.Key, contentDescription = null) },
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Ascii, autoCorrectEnabled = false),
                    supportingText = { Text("请从服务器管理员处通过私密渠道获取") },
                    enabled = !state.isBusy
                )
            }
            Spacer(Modifier.height(10.dp))
            OutlinedTextField(
                value = password,
                onValueChange = { password = it },
                modifier = Modifier.fillMaxWidth(),
                label = { Text(if (resetPassword) "新密码" else "密码") },
                singleLine = true,
                leadingIcon = { Icon(Icons.Outlined.Lock, contentDescription = null) },
                trailingIcon = {
                    IconButton(onClick = { showPassword = !showPassword }) {
                        Icon(
                            imageVector = if (showPassword) Icons.Outlined.VisibilityOff else Icons.Outlined.Visibility,
                            contentDescription = if (showPassword) "隐藏密码" else "显示密码"
                        )
                    }
                },
                visualTransformation = if (showPassword) VisualTransformation.None else PasswordVisualTransformation(),
                keyboardOptions = androidx.compose.foundation.text.KeyboardOptions(keyboardType = KeyboardType.Password),
                enabled = !state.isBusy
            )
            if (register || resetPassword) {
                Spacer(Modifier.height(10.dp))
                OutlinedTextField(
                    value = confirmPassword,
                    onValueChange = { confirmPassword = it },
                    modifier = Modifier.fillMaxWidth(),
                    label = { Text(if (resetPassword) "确认新密码" else "确认密码") },
                    singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = androidx.compose.foundation.text.KeyboardOptions(keyboardType = KeyboardType.Password),
                    enabled = !state.isBusy
                )
            }
            Spacer(Modifier.height(20.dp))
            Button(
                onClick = {
                    if (resetPassword) viewModel.requestPasswordReset(username, recoveryCode, password, confirmPassword)
                    else viewModel.authenticate(username, password, confirmPassword)
                },
                modifier = Modifier.fillMaxWidth(),
                enabled = !state.isBusy && state.protocolReady && state.connectionState == ConnectionState.Connected
            ) {
                if (state.isBusy) {
                    CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                    Spacer(Modifier.width(8.dp))
                }
                Text(if (resetPassword) "重置密码" else if (register) "注册并登录" else "登录")
            }
            if (state.connectionState == ConnectionState.Disconnected) {
                OutlinedButton(onClick = viewModel::connect, modifier = Modifier.fillMaxWidth()) {
                    Icon(Icons.Outlined.Refresh, contentDescription = null)
                    Spacer(Modifier.width(8.dp))
                    Text("重新连接")
                }
            }
            if (resetPassword) {
                TextButton(
                    onClick = viewModel::toggleAuthMode,
                    modifier = Modifier.align(Alignment.CenterHorizontally),
                    enabled = !state.isBusy
                ) {
                    Text("返回登录")
                }
            } else {
                if (!register && state.passwordResetEnabled) {
                    TextButton(
                        onClick = viewModel::openPasswordReset,
                        modifier = Modifier.align(Alignment.CenterHorizontally),
                        enabled = !state.isBusy
                    ) {
                        Text("忘记密码？")
                    }
                }
                if (state.registrationEnabled) {
                    TextButton(
                        onClick = viewModel::toggleAuthMode,
                        modifier = Modifier.align(Alignment.CenterHorizontally),
                        enabled = !state.isBusy
                    ) {
                        Text(if (register) "已有账号？返回登录" else "还没有账号？注册一个")
                    }
                }
            }
            TextButton(
                onClick = viewModel::openSetup,
                modifier = Modifier.align(Alignment.CenterHorizontally),
                enabled = !state.isBusy
            ) {
                Icon(Icons.Outlined.Settings, contentDescription = null)
                Spacer(Modifier.width(6.dp))
                Text("修改服务器设置")
            }
            NoticeText(state.notice)
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ChatScreen(state: AnoUiState, viewModel: AnoViewModel) {
    val listState = rememberLazyListState()
    val snackbarHostState = remember { SnackbarHostState() }
    var menuExpanded by remember { mutableStateOf(false) }
    var retryConfirmationId by remember { mutableStateOf<String?>(null) }
    val imagePicker = rememberLauncherForActivityResult(
        ActivityResultContracts.PickMultipleVisualMedia()
    ) { uris -> viewModel.pickImages(uris) }

    LaunchedEffect(state.messages.size, state.pendingRequestId) {
        val count = state.messages.size + if (state.pendingRequestId != null) 1 else 0
        if (count > 0) listState.animateScrollToItem(count - 1)
    }
    LaunchedEffect(state.notice) {
        state.notice?.let { message ->
            if (message != "正在连接服务器…") snackbarHostState.showSnackbar(message)
            viewModel.clearNotice(message)
        }
    }

    Scaffold(
        modifier = Modifier.fillMaxSize(),
        contentWindowInsets = WindowInsets.safeDrawing,
        topBar = {
            TopAppBar(
                title = {
                    Column {
                        Text("ANO", style = MaterialTheme.typography.titleLarge)
                        Text(
                            text = if (state.connectionState == ConnectionState.Ready) {
                                if (state.account?.qqUserId != null) "多端记忆已同步" else "移动端独立记忆"
                            } else connectionLabel(state.connectionState),
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant
                        )
                    }
                },
                navigationIcon = {
                    Surface(
                        modifier = Modifier.padding(start = 16.dp).size(34.dp),
                        shape = RoundedCornerShape(11.dp),
                        color = MaterialTheme.colorScheme.primary
                    ) {
                        Box(contentAlignment = Alignment.Center) {
                            Text("A", color = MaterialTheme.colorScheme.onPrimary, style = MaterialTheme.typography.labelLarge)
                        }
                    }
                },
                actions = {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        ConnectionDot(state.connectionState)
                        Spacer(Modifier.width(10.dp))
                        Box {
                            IconButton(onClick = { menuExpanded = true }) {
                                Icon(Icons.Outlined.MoreVert, contentDescription = "更多")
                            }
                            DropdownMenu(
                                expanded = menuExpanded,
                                onDismissRequest = { menuExpanded = false }
                            ) {
                                DropdownMenuItem(
                                    text = { Text("我的与设置") },
                                    leadingIcon = { Icon(Icons.Outlined.AccountCircle, contentDescription = null) },
                                    onClick = {
                                        menuExpanded = false
                                        viewModel.openMine()
                                    }
                                )
                            }
                        }
                        Spacer(Modifier.width(4.dp))
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(containerColor = MaterialTheme.colorScheme.background)
            )
        },
        bottomBar = {
            Column(Modifier.navigationBarsPadding().imePadding().padding(bottom = 6.dp)) {
                if (state.connectionState != ConnectionState.Ready) {
                    Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
                        Text(connectionLabel(state.connectionState), Modifier.weight(1f),
                            style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        TextButton(onClick = viewModel::connect,
                            enabled = state.connectionState == ConnectionState.Disconnected) { Text("重新连接") }
                    }
                }
                ChatInput(
                    sending = state.pendingRequestId != null,
                    connected = state.connectionState == ConnectionState.Ready,
                    maxChars = state.maxTextChars,
                    images = state.selectedImages,
                    imageInputEnabled = state.imageInputEnabled,
                    imageProcessing = state.imageProcessing,
                    availableModelGroups = state.availableModelGroups,
                    selectedModelGroup = state.selectedModelGroup,
                    drawImageEnabled = state.drawImageEnabled,
                    allowDrawThisTurn = state.allowDrawThisTurn,
                    onModelGroupSelected = viewModel::selectModelGroup,
                    onAllowDrawChanged = viewModel::setAllowDrawThisTurn,
                    onPickImages = {
                        imagePicker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
                    },
                    onRemoveImage = viewModel::removeSelectedImage,
                    onSend = viewModel::sendMessage,
                    onCancel = viewModel::cancelMessage
                )
            }
        },
        snackbarHost = { SnackbarHost(snackbarHostState) }
    ) { padding ->
        LazyColumn(
            state = listState,
            modifier = Modifier
                .fillMaxSize()
                .padding(padding),
            contentPadding = PaddingValues(horizontal = 14.dp, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp)
        ) {
            if (state.messages.isEmpty()) {
                item { EmptyChatState(state) }
            }
            items(state.messages, key = { it.key }) { item ->
                ChatMessage(
                    item = item,
                    largeText = state.largeText,
                    onRetry = {
                        if (item.retryNeedsConfirmation) retryConfirmationId = item.id
                        else viewModel.retryMessage(item.id)
                    }
                )
            }
            if (state.pendingRequestId != null) {
                item(key = "typing") { TypingIndicator() }
            }
        }
    }

    val retryConfirmationItem = state.messages.firstOrNull { it.id == retryConfirmationId && it.retryable }
    if (retryConfirmationItem != null) {
        AlertDialog(
            onDismissRequest = { retryConfirmationId = null },
            title = { Text("确认重新发送？") },
            text = { Text("上一轮可能已经执行或写入记忆。重新发送会再次消耗额度，也可能产生重复记录。") },
            confirmButton = {
                TextButton(onClick = {
                    viewModel.retryMessage(retryConfirmationItem.id, confirmUncertain = true)
                    retryConfirmationId = null
                }) { Text("仍然重试") }
            },
            dismissButton = {
                TextButton(onClick = { retryConfirmationId = null }) { Text("取消") }
            }
        )
    }
}

@Composable
private fun ChatInput(
    sending: Boolean,
    connected: Boolean,
    maxChars: Int,
    images: List<ChatImage>,
    imageInputEnabled: Boolean,
    imageProcessing: Boolean,
    availableModelGroups: List<String>,
    selectedModelGroup: String,
    drawImageEnabled: Boolean,
    allowDrawThisTurn: Boolean,
    onModelGroupSelected: (String) -> Unit,
    onAllowDrawChanged: (Boolean) -> Unit,
    onPickImages: () -> Unit,
    onRemoveImage: (Int) -> Unit,
    onSend: (String) -> Boolean,
    onCancel: () -> Unit
) {
    var text by rememberSaveable { mutableStateOf("") }
    var modelMenuExpanded by rememberSaveable { mutableStateOf(false) }
    Surface(modifier = Modifier.fillMaxWidth(), color = MaterialTheme.colorScheme.background) {
        Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
            if (images.isNotEmpty()) {
                LazyRow(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.padding(bottom = 6.dp)) {
                    itemsIndexed(images) { index, image ->
                        ImageThumbnail(image, Modifier.size(76.dp), onRemove = { onRemoveImage(index) })
                    }
                }
            }
            if (imageProcessing) {
                Text("正在读取原图…", style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.padding(start = 8.dp, bottom = 4.dp))
            } else if (connected && !imageInputEnabled) {
                Text("服务端尚未启用图片消息", style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.padding(start = 8.dp, bottom = 4.dp))
            }
            Row(verticalAlignment = Alignment.Bottom) {
                IconButton(
                    onClick = onPickImages,
                    enabled = connected && !sending && !imageProcessing && imageInputEnabled
                ) {
                    Icon(Icons.Outlined.AddPhotoAlternate, contentDescription = "添加图片")
                }
                OutlinedTextField(
                    value = text,
                    onValueChange = { text = it },
                    modifier = Modifier.weight(1f),
                    placeholder = { Text(if (images.isEmpty()) "输入消息…" else "添加说明（可选）") },
                    minLines = 1,
                    maxLines = 5,
                    shape = RoundedCornerShape(22.dp),
                    isError = text.length > maxChars,
                    supportingText = if (text.length > maxChars) { { Text("最多 $maxChars 个字符") } } else null
                )
                Spacer(Modifier.width(4.dp))
                if (sending) {
                    IconButton(onClick = onCancel) { Icon(Icons.Outlined.StopCircle, contentDescription = "停止生成") }
                } else {
                    IconButton(
                        onClick = { if (onSend(text)) text = "" },
                        enabled = connected && !imageProcessing && text.length <= maxChars && (text.isNotBlank() || images.isNotEmpty())
                    ) {
                        Icon(Icons.AutoMirrored.Filled.Send, contentDescription = "发送")
                    }
                }
            }
            if (drawImageEnabled || availableModelGroups.size > 1) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(start = 4.dp, top = 2.dp, bottom = 2.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    if (drawImageEnabled) {
                        FilterChip(
                            selected = allowDrawThisTurn,
                            onClick = { onAllowDrawChanged(!allowDrawThisTurn) },
                            enabled = connected && !sending,
                            label = { Text("允许绘图") },
                            leadingIcon = { Icon(Icons.Outlined.AutoAwesome, contentDescription = null, modifier = Modifier.size(18.dp)) }
                        )
                    }
                    if (availableModelGroups.size > 1) {
                        Box {
                            FilterChip(
                                selected = selectedModelGroup != "flash",
                                onClick = { modelMenuExpanded = true },
                                enabled = connected && !sending,
                                label = { Text(modelGroupLabel(selectedModelGroup)) },
                                leadingIcon = { Icon(Icons.Outlined.Tune, contentDescription = null, modifier = Modifier.size(18.dp)) }
                            )
                            DropdownMenu(expanded = modelMenuExpanded, onDismissRequest = { modelMenuExpanded = false }) {
                                availableModelGroups.forEach { group ->
                                    DropdownMenuItem(
                                        text = { Text(modelGroupLabel(group)) },
                                        leadingIcon = if (group == selectedModelGroup) {
                                            { Icon(Icons.Outlined.CheckCircle, contentDescription = null) }
                                        } else null,
                                        onClick = {
                                            onModelGroupSelected(group)
                                            modelMenuExpanded = false
                                        }
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

private fun modelGroupLabel(group: String): String = when (group) {
    "pro" -> "专业模型"
    "ultra" -> "旗舰模型"
    else -> "快速模型"
}

@Composable
private fun ImageThumbnail(
    image: ChatImage,
    modifier: Modifier = Modifier,
    contentScale: ContentScale = ContentScale.Crop,
    onRemove: (() -> Unit)? = null
) {
    val bitmap = remember(image) { BitmapFactory.decodeByteArray(image.previewBytes, 0, image.previewBytes.size)?.asImageBitmap() }
    Box(modifier.clip(RoundedCornerShape(12.dp)).background(MaterialTheme.colorScheme.surfaceVariant)) {
        if (bitmap != null) {
            Image(bitmap, contentDescription = "附加图片", contentScale = contentScale, modifier = Modifier.fillMaxSize())
        } else {
            Text("图片无法显示", modifier = Modifier.align(Alignment.Center), style = MaterialTheme.typography.labelSmall)
        }
        if (onRemove != null) {
            Surface(
                modifier = Modifier.align(Alignment.TopEnd).padding(4.dp).size(24.dp).clickable(onClick = onRemove),
                shape = CircleShape, color = MaterialTheme.colorScheme.surface.copy(alpha = 0.92f)
            ) { Box(contentAlignment = Alignment.Center) { Text("×", style = MaterialTheme.typography.titleMedium) } }
        }
    }
}

@Composable
private fun ChatMessage(item: ChatItem, largeText: Boolean, onRetry: () -> Unit) {
    val user = item.role == ChatRole.User
    Column(
        modifier = Modifier.fillMaxWidth(),
        horizontalAlignment = if (user) Alignment.End else Alignment.Start
    ) {
        Text(
            text = if (user) "你" else "ANO",
            style = MaterialTheme.typography.labelSmall,
            color = if (user) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.primary,
            modifier = Modifier.padding(horizontal = 4.dp, vertical = 2.dp)
        )
        if (user) {
            Surface(
                modifier = Modifier.fillMaxWidth(0.88f),
                color = MaterialTheme.colorScheme.primaryContainer,
                contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
                shape = RoundedCornerShape(18.dp, 18.dp, 4.dp, 18.dp)
            ) {
                Column(Modifier.padding(horizontal = 10.dp, vertical = 10.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (item.text.isNotBlank()) Text(item.text, fontSize = if (largeText) 17.sp else 15.sp)
                    if (item.images.isNotEmpty()) {
                        LazyRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            items(item.images) { image -> ImageThumbnail(image, Modifier.size(150.dp), contentScale = ContentScale.Fit) }
                        }
                    }
                }
            }
            item.statusText?.let { status ->
                Row(
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 4.dp, vertical = 3.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween
                ) {
                    Text(status, color = MaterialTheme.colorScheme.error,
                        style = MaterialTheme.typography.labelSmall, modifier = Modifier.weight(1f))
                    if (item.retryable) {
                        TextButton(onClick = onRetry) {
                            Icon(Icons.Outlined.Refresh, contentDescription = null, modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("重试")
                        }
                    }
                }
            }
        } else {
            Column(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (item.images.isNotEmpty()) {
                    LazyRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        items(item.images) { image ->
                            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                ImageThumbnail(image, Modifier.size(220.dp), contentScale = ContentScale.Fit)
                                image.caption?.let { caption ->
                                    Text(caption, style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                            }
                        }
                    }
                }
                if (item.format == "markdown") {
                    MarkdownText(markdown = item.text, largeText = largeText,
                        modifier = Modifier.fillMaxWidth())
                } else {
                    Text(item.text, modifier = Modifier.fillMaxWidth(), fontSize = if (largeText) 18.sp else 16.sp)
                }
            }
            item.metrics?.let { metrics ->
                val tokenText = when {
                    metrics.inputTokens != null && metrics.outputTokens != null ->
                        "输入 ${metrics.inputTokens} · 输出 ${metrics.outputTokens}"
                    metrics.inputTokens != null -> "输入 ${metrics.inputTokens}"
                    metrics.outputTokens != null -> "输出 ${metrics.outputTokens}"
                    metrics.usageIncomplete -> "Token 用量不完整"
                    else -> null
                }
                val details = listOfNotNull(
                    tokenText,
                    metrics.elapsedMs?.let { "耗时 ${formatElapsed(it)}" },
                    if (metrics.usageIncomplete && tokenText != null && tokenText != "Token 用量不完整") "部分用量" else null
                )
                if (details.isNotEmpty()) {
                    Text(
                        details.joinToString(" · "),
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(start = 4.dp, top = 3.dp)
                    )
                }
            }
        }
    }
}

private fun formatElapsed(elapsedMs: Long): String =
    if (elapsedMs < 1_000) "${elapsedMs}ms" else "%.1fs".format(Locale.ROOT, elapsedMs / 1_000.0)

@Composable
private fun TypingIndicator() {
    Row(
        modifier = Modifier.padding(start = 4.dp, top = 4.dp),
        verticalAlignment = Alignment.CenterVertically
    ) {
        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
        Spacer(Modifier.width(8.dp))
        Text("ANO 正在思考…", color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun EmptyChatState(state: AnoUiState) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(top = 100.dp, bottom = 80.dp),
        horizontalAlignment = Alignment.CenterHorizontally
    ) {
        Icon(
            Icons.Outlined.ChatBubbleOutline,
            contentDescription = null,
            modifier = Modifier.size(46.dp),
            tint = MaterialTheme.colorScheme.primary
        )
        Spacer(Modifier.height(14.dp))
        Text("开始和 ANO 对话", style = MaterialTheme.typography.titleLarge)
        Spacer(Modifier.height(6.dp))
        Text(
            if (state.account?.qqUserId != null) "当前会话会继续使用已绑定 QQ 的记忆" else "绑定 QQ 后，可以在 QQ 和移动端共享记忆",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun MineScreen(state: AnoUiState, viewModel: AnoViewModel) {
    var adminSectionRevealed by remember(state.account?.id) { mutableStateOf(false) }
    var versionTapCount by remember { mutableIntStateOf(0) }
    var lastVersionTapAt by remember { mutableLongStateOf(0L) }
    Scaffold(
        modifier = Modifier.fillMaxSize(),
        contentWindowInsets = WindowInsets.safeDrawing,
        topBar = { AppTopBar("我的与设置", viewModel::openChat) }
    ) { padding ->
        LazyColumn(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding),
            contentPadding = PaddingValues(horizontal = 18.dp, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp)
        ) {
            item { AccountHeader(state) }
            if (state.notice != null) item { NoticeText(state.notice) }
            item {
                SettingsSection("记忆与设备") {
                    SettingRow(
                        icon = if (state.account?.qqUserId != null) Icons.Outlined.Link else Icons.Outlined.LinkOff,
                        title = if (state.account?.qqUserId != null) "QQ 记忆已绑定" else "绑定 QQ 记忆",
                        subtitle = state.account?.qqUserId?.let { "QQ $it · 已共享记忆" } ?: "绑定后 QQ 和移动端会使用同一份记忆",
                        onClick = viewModel::openBinding
                    )
                    HorizontalDivider()
                    SettingRow(
                        icon = Icons.Outlined.Smartphone,
                        title = "当前设备",
                        subtitle = viewModel.deviceLabel,
                        onClick = null
                    )
                    HorizontalDivider()
                    SettingSwitchRow(
                        icon = Icons.Outlined.Tune,
                        title = "大字号阅读",
                        subtitle = "放大聊天正文和 Markdown 内容",
                        checked = state.largeText,
                        onCheckedChange = { viewModel.toggleLargeText() }
                    )
                }
            }
            item {
                SettingsSection("连接") {
                    SettingRow(
                        icon = Icons.Outlined.Cloud,
                        title = "服务器设置",
                        subtitle = state.serverUrl,
                        onClick = viewModel::openSetup
                    )
                    HorizontalDivider()
                    SettingRow(
                        icon = Icons.Outlined.Refresh,
                        title = "重新连接",
                        subtitle = connectionLabel(state.connectionState),
                        onClick = viewModel::connect
                    )
                    HorizontalDivider()
                    SettingRow(
                        icon = Icons.Outlined.Info,
                        title = "ANO 客户端版本",
                        subtitle = "${BuildConfig.VERSION_NAME}（Build ${BuildConfig.VERSION_CODE}）",
                        onClick = {
                            val now = SystemClock.elapsedRealtime()
                            versionTapCount = if (now - lastVersionTapAt > 10_000) 1 else versionTapCount + 1
                            lastVersionTapAt = now
                            if (versionTapCount >= 16) {
                                adminSectionRevealed = true
                                versionTapCount = 0
                            }
                        },
                        showChevron = false
                    )
                }
            }
            if (adminSectionRevealed) item { AdminEnrollmentSection(state, viewModel) }
            item {
                OutlinedButton(
                    onClick = viewModel::logout,
                    modifier = Modifier.fillMaxWidth(),
                    enabled = !state.isBusy,
                    colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.error)
                ) {
                    Icon(Icons.AutoMirrored.Outlined.Logout, contentDescription = null)
                    Spacer(Modifier.width(8.dp))
                    Text("退出当前账号")
                }
            }
        }
    }
}

@Composable
private fun AdminEnrollmentSection(state: AnoUiState, viewModel: AnoViewModel) {
    var code by remember { mutableStateOf("") }
    var showCode by remember { mutableStateOf(false) }
    var now by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(state.adminEnrollmentPendingUntil) {
        code = ""
        showCode = false
        while (state.adminEnrollmentPendingUntil != null && now < state.adminEnrollmentPendingUntil) {
            now = System.currentTimeMillis()
            delay(1_000)
        }
        now = System.currentTimeMillis()
    }
    val challengeActive = state.adminEnrollmentPendingUntil?.let { it > now } == true
    val remainingMinutes = state.adminEnrollmentPendingUntil?.let { ((it - now).coerceAtLeast(0) / 60_000) }

    SettingsSection("账号权限") {
        when {
            state.account?.role == "admin" -> {
                SettingRow(
                    icon = Icons.Outlined.Security,
                    title = "管理员身份已启用",
                    subtitle = "由服务端确认；可使用服务端开放的只读工具",
                    onClick = null
                )
            }
            !state.adminEnrollmentEnabled -> {
                SettingRow(
                    icon = Icons.Outlined.Lock,
                    title = "普通账号",
                    subtitle = "当前服务器未提供管理员身份申请功能",
                    onClick = null
                )
            }
            else -> {
                Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp)) {
                    Text(
                        "管理员身份需由运行插件的服务器控制台授权。申请后，授权码只显示在服务端控制台；请只向可信任的服务器管理者索取。",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                    Spacer(Modifier.height(12.dp))
                    if (!challengeActive) {
                        Button(
                            onClick = viewModel::requestAdminEnrollment,
                            modifier = Modifier.fillMaxWidth(),
                            enabled = state.connectionState == ConnectionState.Ready && !state.adminEnrollmentBusy
                        ) {
                            if (state.adminEnrollmentBusy) {
                                CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                                Spacer(Modifier.width(8.dp))
                            } else {
                                Icon(Icons.Outlined.Security, contentDescription = null)
                                Spacer(Modifier.width(8.dp))
                            }
                            Text(if (state.adminEnrollmentPendingUntil == null) "申请管理员身份" else "授权码已过期，重新申请")
                        }
                    } else {
                        Text(
                            "申请已发送。请在运行 AI-Plugin 的服务端控制台查看授权码（剩余约 ${remainingMinutes ?: 0} 分钟），不要将授权码发给他人。",
                            style = MaterialTheme.typography.bodyMedium
                        )
                        Spacer(Modifier.height(10.dp))
                        OutlinedTextField(
                            value = code,
                            onValueChange = { value ->
                                code = value.filter { char -> char in 'A'..'Z' || char in 'a'..'z' || char in '0'..'9' || char == '_' || char == '-' }.take(12)
                            },
                            modifier = Modifier.fillMaxWidth(),
                            singleLine = true,
                            label = { Text("一次性授权码") },
                            placeholder = { Text("12 位控制台授权码") },
                            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Ascii, autoCorrectEnabled = false),
                            visualTransformation = if (showCode) VisualTransformation.None else PasswordVisualTransformation(),
                            trailingIcon = {
                                IconButton(onClick = { showCode = !showCode }) {
                                    Icon(
                                        if (showCode) Icons.Outlined.VisibilityOff else Icons.Outlined.Visibility,
                                        contentDescription = if (showCode) "隐藏授权码" else "显示授权码"
                                    )
                                }
                            }
                        )
                        Spacer(Modifier.height(10.dp))
                        Button(
                            onClick = {
                                viewModel.confirmAdminEnrollment(code)
                                code = ""
                                showCode = false
                            },
                            modifier = Modifier.fillMaxWidth(),
                            enabled = state.connectionState == ConnectionState.Ready && !state.adminEnrollmentBusy && code.length == 12
                        ) {
                            if (state.adminEnrollmentBusy) {
                                CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                                Spacer(Modifier.width(8.dp))
                            }
                            Text("确认授权")
                        }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun BindingScreen(state: AnoUiState, viewModel: AnoViewModel) {
    var qq by rememberSaveable { mutableStateOf(state.account?.qqUserId.orEmpty()) }
    var token by remember { mutableStateOf("") }
    var showToken by rememberSaveable { mutableStateOf(false) }
    LaunchedEffect(state.account?.qqUserId) {
        if (state.account?.qqUserId != null) token = ""
    }

    Scaffold(
        modifier = Modifier.fillMaxSize(),
        contentWindowInsets = WindowInsets.safeDrawing,
        topBar = { AppTopBar("绑定 QQ 记忆", viewModel::openMine) }
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp, vertical = 16.dp)
        ) {
            Surface(
                color = MaterialTheme.colorScheme.secondaryContainer,
                shape = MaterialTheme.shapes.medium
            ) {
                Row(Modifier.padding(16.dp), verticalAlignment = Alignment.Top) {
                    Icon(Icons.Outlined.Security, contentDescription = null, tint = MaterialTheme.colorScheme.primary)
                    Spacer(Modifier.width(12.dp))
                    Column {
                        Text("一次性绑定码是必要的安全凭据", style = MaterialTheme.typography.titleSmall)
                        Spacer(Modifier.height(4.dp))
                        Text(
                            "让机器人主人发送 #ai移动端绑定码 QQ号，再从服务器控制台复制绑定码。5 分钟内有效，只能使用一次。绑定前的移动端记忆保留，不会自动合并到 QQ 记忆。",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSecondaryContainer
                        )
                    }
                }
            }
            Spacer(Modifier.height(22.dp))
            OutlinedTextField(
                value = qq,
                onValueChange = { qq = it.filter(Char::isDigit).take(12) },
                modifier = Modifier.fillMaxWidth(),
                label = { Text("QQ 号") },
                singleLine = true,
                leadingIcon = { Icon(Icons.Outlined.AccountCircle, contentDescription = null) },
                keyboardOptions = androidx.compose.foundation.text.KeyboardOptions(keyboardType = KeyboardType.Number),
                enabled = state.account?.qqUserId == null && !state.isBusy
            )
            Spacer(Modifier.height(10.dp))
            OutlinedTextField(
                value = token,
                onValueChange = { token = it },
                modifier = Modifier.fillMaxWidth(),
                label = { Text("一次性绑定码") },
                singleLine = true,
                leadingIcon = { Icon(Icons.Outlined.Key, contentDescription = null) },
                trailingIcon = {
                    IconButton(onClick = { showToken = !showToken }) {
                        Icon(
                            if (showToken) Icons.Outlined.VisibilityOff else Icons.Outlined.Visibility,
                            contentDescription = if (showToken) "隐藏绑定码" else "显示绑定码"
                        )
                    }
                },
                visualTransformation = if (showToken) VisualTransformation.None else PasswordVisualTransformation(),
                enabled = state.account?.qqUserId == null && !state.isBusy
            )
            Spacer(Modifier.height(20.dp))
            Button(
                onClick = { viewModel.bindQq(qq, token) },
                modifier = Modifier.fillMaxWidth(),
                enabled = state.account?.qqUserId == null && !state.isBusy
            ) {
                if (state.isBusy) {
                    CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                    Spacer(Modifier.width(8.dp))
                }
                Text(if (state.account?.qqUserId == null) "绑定并共享记忆" else "已绑定 QQ")
            }
            if (state.account?.qqUserId != null) {
                Spacer(Modifier.height(12.dp))
                Text(
                    "当前已绑定 QQ ${state.account.qqUserId}。移动端和 QQ 端的后续对话会写入同一记忆身份。",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
            NoticeText(state.notice)
        }
    }
}

@Composable
private fun AccountHeader(state: AnoUiState) {
    Row(Modifier.padding(vertical = 12.dp), verticalAlignment = Alignment.CenterVertically) {
            Surface(
                modifier = Modifier.size(54.dp),
                shape = RoundedCornerShape(16.dp),
                color = MaterialTheme.colorScheme.primary
            ) {
                Box(contentAlignment = Alignment.Center) {
                    Text("A", style = MaterialTheme.typography.headlineSmall, color = MaterialTheme.colorScheme.onPrimary)
                }
            }
            Spacer(Modifier.width(14.dp))
            Column(Modifier.weight(1f)) {
                Text(state.account?.username.orEmpty(), style = MaterialTheme.typography.titleLarge)
                Text(
                    if (state.account?.qqUserId != null) "已绑定 QQ ${state.account.qqUserId}" else "移动端账号",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
            ConnectionDot(state.connectionState)
    }
}

@Composable
private fun SettingsSection(title: String, content: @Composable ColumnScope.() -> Unit) {
    Column {
        Text(
            title,
            style = MaterialTheme.typography.labelLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(start = 4.dp, bottom = 7.dp)
        )
        Column(modifier = Modifier.fillMaxWidth(), content = content)
    }
}

@Composable
private fun SettingRow(
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    title: String,
    subtitle: String,
    onClick: (() -> Unit)?,
    showChevron: Boolean = onClick != null
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalAlignment = Alignment.CenterVertically
    ) {
        Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(14.dp))
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        if (showChevron) Icon(Icons.Outlined.ChevronRight, contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun SettingSwitchRow(
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    title: String,
    subtitle: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable { onCheckedChange(!checked) }
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically
    ) {
        Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.primary)
        Spacer(Modifier.width(14.dp))
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Switch(checked = checked, onCheckedChange = onCheckedChange)
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun AppTopBar(title: String, onBack: () -> Unit) {
    TopAppBar(
        title = { Text(title) },
        navigationIcon = {
            IconButton(onClick = onBack) {
                Icon(Icons.AutoMirrored.Outlined.ArrowBack, contentDescription = "返回")
            }
        },
        colors = TopAppBarDefaults.topAppBarColors(containerColor = MaterialTheme.colorScheme.background)
    )
}

@Composable
private fun OnboardingScaffold(content: @Composable () -> Unit) {
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            .safeDrawingPadding()
            .imePadding()
            .padding(vertical = 20.dp)
    ) {
        content()
    }
}

@Composable
private fun AnoMark(compact: Boolean = false) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Surface(
            modifier = Modifier.size(if (compact) 42.dp else 52.dp),
            shape = RoundedCornerShape(if (compact) 12.dp else 16.dp),
            color = MaterialTheme.colorScheme.primary
        ) {
            Text(
                text = "A",
                modifier = Modifier.padding(if (compact) 8.dp else 10.dp),
                color = MaterialTheme.colorScheme.onPrimary,
                style = MaterialTheme.typography.headlineMedium
            )
        }
        Spacer(Modifier.width(12.dp))
        Text("ANO", style = MaterialTheme.typography.headlineSmall, color = MaterialTheme.colorScheme.primary)
    }
}

@Composable
private fun SecurityNote() {
    Row(verticalAlignment = Alignment.Top) {
        Icon(Icons.Outlined.Security, contentDescription = null, tint = MaterialTheme.colorScheme.primary)
        Spacer(Modifier.width(10.dp))
        Text(
            "建议公网部署时使用 WSS。ANO 不会关闭 TLS 证书校验，也不会把接入码写入聊天内容。",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant
        )
    }
}

@Composable
private fun NoticeText(notice: String?) {
    if (!notice.isNullOrBlank() && !notice.startsWith("正在连接")) {
        val success = notice.contains("成功") || notice.startsWith("已") || notice.endsWith("已更新")
        val color = if (success) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.error
        Row(
            modifier = Modifier.padding(top = 12.dp),
            verticalAlignment = Alignment.Top
        ) {
            Icon(if (success) Icons.Outlined.CheckCircle else Icons.Outlined.ErrorOutline,
                contentDescription = null, tint = color)
            Spacer(Modifier.width(8.dp))
            Text(notice, color = color, style = MaterialTheme.typography.bodySmall)
        }
    }
}

@Composable
private fun ConnectionBadge(connectionState: ConnectionState) {
    Surface(
        color = connectionColor(connectionState).copy(alpha = 0.14f),
        shape = RoundedCornerShape(50)
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            ConnectionDot(connectionState)
            Spacer(Modifier.width(7.dp))
            Text(connectionLabel(connectionState), style = MaterialTheme.typography.labelMedium)
        }
    }
}

@Composable
private fun ConnectionDot(connectionState: ConnectionState) {
    Box(
        modifier = Modifier
            .size(9.dp)
            .clip(CircleShape)
            .background(connectionColor(connectionState))
    )
}

private fun connectionLabel(state: ConnectionState): String = when (state) {
    ConnectionState.Disconnected -> "未连接"
    ConnectionState.Connecting -> "连接中"
    ConnectionState.Connected -> "已连接"
    ConnectionState.Authenticating -> "认证中"
    ConnectionState.Ready -> "在线"
}

@Composable
private fun connectionColor(state: ConnectionState): Color = when (state) {
    ConnectionState.Disconnected -> MaterialTheme.colorScheme.error
    ConnectionState.Connecting, ConnectionState.Authenticating -> MaterialTheme.colorScheme.tertiary
    ConnectionState.Connected, ConnectionState.Ready -> Color(0xFF2E7D32)
}
