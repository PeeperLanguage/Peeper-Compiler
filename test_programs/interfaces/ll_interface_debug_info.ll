source_filename = "<fixture>/src/main.peep"

@.table.0 = private unnamed_addr constant [1 x ptr] [ptr @"ll_interface_debug_info:main.Square::area"]
@.str.0 = private unnamed_addr constant [44 x i8] c"panic: wrong area\0A  - at src/main.peep:20:9\0A"

define i32 @"ll_interface_debug_info:main.Square::area"(ptr %a0) !dbg !8 {
entry:
  %s0 = alloca [8 x i8], align 8
  call void @llvm.dbg.declare(metadata ptr %s0, metadata !9, metadata !DIExpression()), !dbg !10
  br label %bb0
bb0:
  store ptr %a0, ptr %s0, !dbg !10
  %i1.a = load ptr, ptr %s0, !dbg !11
  %i1 = load i32, ptr %i1.a, !dbg !11
  %i2.a = load ptr, ptr %s0, !dbg !12
  %i2 = load i32, ptr %i2.a, !dbg !12
  %i3 = mul i32 %i1, %i2, !dbg !11
  ret i32 %i3, !dbg !13
}

define i32 @"ll_interface_debug_info:main.area_of"(ptr %a0) !dbg !21 {
entry:
  call void @llvm.dbg.declare(metadata ptr %a0, metadata !22, metadata !DIExpression()), !dbg !23
  %s1 = alloca [16 x i8], align 8
  br label %bb0
bb0:
  %i0 = load ptr, ptr %a0, !dbg !24
  %i1.a = getelementptr inbounds i8, ptr %a0, i64 8, !dbg !24
  %i1 = load ptr, ptr %i1.a, !dbg !24
  store ptr %i0, ptr %s1, !dbg !24
  %i3 = getelementptr inbounds i8, ptr %s1, i64 8, !dbg !24
  store ptr %i1, ptr %i3, !dbg !24
  %i4 = load ptr, ptr %s1, !dbg !24
  %i5.a = getelementptr inbounds i8, ptr %s1, i64 8, !dbg !24
  %i5 = load ptr, ptr %i5.a, !dbg !24
  %i6 = load ptr, ptr %i5, !dbg !24
  %i7 = call i32 %i6(ptr %i4), !dbg !24
  ret i32 %i7, !dbg !25
}

define void @"ll_interface_debug_info:main.main"() !dbg !27 {
entry:
  %s0 = alloca [4 x i8], align 4
  %s1 = alloca [16 x i8], align 8
  call void @llvm.dbg.declare(metadata ptr %s1, metadata !33, metadata !DIExpression()), !dbg !34
  %s2 = alloca [4 x i8], align 4
  call void @llvm.dbg.declare(metadata ptr %s2, metadata !35, metadata !DIExpression()), !dbg !36
  %s3 = alloca [4 x i8], align 4
  %s4 = alloca [16 x i8], align 8
  br label %bb0
bb0:
  store i32 2, ptr %s3, !dbg !37
  call void @llvm.memcpy.p0.p0.i64(ptr %s0, ptr %s3, i64 4, i1 false), !dbg !38
  store ptr %s0, ptr %s1, !dbg !38
  %i4 = getelementptr inbounds i8, ptr %s1, i64 8, !dbg !38
  store ptr @.table.0, ptr %i4, !dbg !38
  %i6 = load ptr, ptr %s1, !dbg !39
  %i7.a = getelementptr inbounds i8, ptr %s1, i64 8, !dbg !39
  %i7 = load ptr, ptr %i7.a, !dbg !39
  store ptr %i6, ptr %s4, !dbg !39
  %i9 = getelementptr inbounds i8, ptr %s4, i64 8, !dbg !39
  store ptr %i7, ptr %i9, !dbg !39
  %i11 = call i32 @"ll_interface_debug_info:main.area_of"(ptr %s4), !dbg !40
  store i32 %i11, ptr %s2, !dbg !41
  %i14 = load i32, ptr %s2, !dbg !42
  %i15.c = icmp ne i32 %i14, 4, !dbg !42
  br i1 %i15.c, label %bb1, label %bb2, !dbg !42
bb1:
  call i32 @"peeper_rt_v1_write"(i32 2, ptr @.str.0, i32 44), !dbg !43
  call void @"peeper_rt_v1_exit"(i32 101), !dbg !43
  unreachable
bb2:
  ret void, !dbg !44
}

declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1)

declare void @"peeper_rt_v1_exit"(i32)

declare i32 @"peeper_rt_v1_write"(i32, ptr, i32)

declare void @llvm.dbg.declare(metadata, metadata, metadata)

!llvm.dbg.cu = !{!1}
!llvm.module.flags = !{!45, !46}
!0 = !DIFile(filename: "main.peep", directory: "<fixture>/src")
!1 = distinct !DICompileUnit(language: DW_LANG_C, file: !0, producer: "peeper", isOptimized: false, runtimeVersion: 0, emissionKind: FullDebug)
!2 = !DIBasicType(name: "i32", size: 32, encoding: DW_ATE_signed)
!3 = !DIDerivedType(tag: DW_TAG_pointer_type, baseType: !4, size: 64)
!5 = !DIDerivedType(tag: DW_TAG_member, name: "side", scope: !4, baseType: !2, offset: 0)
!6 = !{!5}
!4 = distinct !DICompositeType(tag: DW_TAG_structure_type, name: "Square", size: 32, elements: !6)
!7 = !DISubroutineType(types: !{!2, !3})
!8 = distinct !DISubprogram(name: "Square::area", linkageName: "ll_interface_debug_info:main.Square::area", scope: !0, file: !0, line: 10, type: !7, scopeLine: 10, spFlags: DISPFlagDefinition, unit: !1)
!9 = !DILocalVariable(name: "self", arg: 1, scope: !8, file: !0, line: 10, type: !3)
!10 = !DILocation(line: 10, column: 18, scope: !8)
!11 = !DILocation(line: 10, column: 40, scope: !8)
!12 = !DILocation(line: 10, column: 52, scope: !8)
!13 = !DILocation(line: 10, column: 33, scope: !8)
!16 = !DIDerivedType(tag: DW_TAG_member, name: "ptr", scope: !14, baseType: !15, offset: 0)
!17 = !DIDerivedType(tag: DW_TAG_member, name: "table", scope: !14, baseType: !15, offset: 64)
!18 = !{!16, !17}
!14 = distinct !DICompositeType(tag: DW_TAG_structure_type, name: "&Shape", size: 128, elements: !18)
!15 = !DIDerivedType(tag: DW_TAG_pointer_type, baseType: null, size: 64)
!19 = !DIDerivedType(tag: DW_TAG_pointer_type, baseType: !14, size: 64)
!20 = !DISubroutineType(types: !{!2, !19})
!21 = distinct !DISubprogram(name: "area_of", linkageName: "ll_interface_debug_info:main.area_of", scope: !0, file: !0, line: 12, type: !20, scopeLine: 12, spFlags: DISPFlagDefinition, unit: !1)
!22 = !DILocalVariable(name: "shape", arg: 1, scope: !21, file: !0, line: 12, type: !14)
!23 = !DILocation(line: 12, column: 12, scope: !21)
!24 = !DILocation(line: 13, column: 12, scope: !21)
!25 = !DILocation(line: 13, column: 5, scope: !21)
!26 = !DISubroutineType(types: !{null})
!27 = distinct !DISubprogram(name: "main", linkageName: "ll_interface_debug_info:main.main", scope: !0, file: !0, line: 16, type: !26, scopeLine: 16, spFlags: DISPFlagDefinition, unit: !1)
!30 = !DIDerivedType(tag: DW_TAG_member, name: "ptr", scope: !28, baseType: !29, offset: 0)
!31 = !DIDerivedType(tag: DW_TAG_member, name: "table", scope: !28, baseType: !29, offset: 64)
!32 = !{!30, !31}
!28 = distinct !DICompositeType(tag: DW_TAG_structure_type, name: "Shape", size: 128, elements: !32)
!29 = !DIDerivedType(tag: DW_TAG_pointer_type, baseType: null, size: 64)
!33 = !DILocalVariable(name: "owned", scope: !27, file: !0, line: 17, type: !28)
!34 = !DILocation(line: 17, column: 9, scope: !27)
!35 = !DILocalVariable(name: "area", scope: !27, file: !0, line: 18, type: !2)
!36 = !DILocation(line: 18, column: 9, scope: !27)
!37 = !DILocation(line: 17, column: 41, scope: !27)
!38 = !DILocation(line: 17, column: 24, scope: !27)
!39 = !DILocation(line: 18, column: 24, scope: !27)
!40 = !DILocation(line: 18, column: 16, scope: !27)
!41 = !DILocation(line: 18, column: 5, scope: !27)
!42 = !DILocation(line: 19, column: 8, scope: !27)
!43 = !DILocation(line: 20, column: 9, scope: !27)
!44 = !DILocation(line: 22, column: 1, scope: !27)
!45 = !{i32 7, !"Dwarf Version", i32 4}
!46 = !{i32 2, !"Debug Info Version", i32 3}
